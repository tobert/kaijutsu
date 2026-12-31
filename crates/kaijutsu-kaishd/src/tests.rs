use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::Duration;

use kaijutsu_confinement::ConfinementHandle;
use kaijutsu_types::kaishd::{
    FileEditMode, FileEditReply, FileEditRequest, FileReadReply, FileReadRequest, FileWriteReply,
    FileWriteRequest, OpStatusState, Profile, RejectReason, RunKaishReply, RunKaishRequest,
    Termination,
};
use tokio_util::sync::CancellationToken;

use crate::backend::execute_kaish;
use crate::ops::{OpTable, StartOutcome, wait_watch};
use crate::mounts::{MountSpec, Workspace};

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
    fs::write(
        root.join("src/hello.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .unwrap();

    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["add", "."],
        vec!["commit", "-q", "-m", "init"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(&args)
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
    }

    let ws = Arc::new(Workspace::open(root, false).unwrap());
    (dir, ws)
}

/// A context's variables reach the programs a command starts, not only the
/// command's own text. `HOME` stays the workspace root.
#[tokio::test]
async fn an_exec_program_sees_the_request_s_variables() {
    let (_dir, ws) = setup_repo();
    let mut req = make_req("env", "", "/usr/bin/env");
    req.read_only = false;
    for (name, value) in [("RUSTUP_HOME", "/work/rustup"), ("HOME", "/work/elsewhere")] {
        req.env.push(kaijutsu_types::kaishd::EnvVar { name: name.into(), value: value.into() });
    }
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws), ConfinementHandle::noop_for_tests(), Profile::Exec, req, CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0, "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.lines().any(|l| l == "RUSTUP_HOME=/work/rustup"), "{out}");
    assert!(out.lines().any(|l| l == format!("HOME={}", ws.root_path().display())), "{out}");
}

#[tokio::test]
async fn confined_kaish_runs_readonly_pipelines_git_info_and_blocks_escapes_and_writes() {
    let (_dir, ws) = setup_repo();
    let conf = ConfinementHandle::noop_for_tests();

    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        conf.clone(),
        Profile::ReadOnly,
        make_req("op1", "", "grep -n 'println' src/hello.rs"),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0, "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("println"));
    assert!(o.source_head.is_some());

    // External binaries must be refused in ReadOnly even by absolute path!
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        conf.clone(),
        Profile::ReadOnly,
        make_req("ext-ro", "", "/usr/bin/id"),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_ne!(o.exit_code, 0, "ReadOnly must refuse /usr/bin/id");

    // Per-request cwd + cd inside workspace updates returned rel cwd
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        conf.clone(),
        Profile::ReadOnly,
        make_req("op2", "", "cd src && pwd"),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0);
    assert_eq!(o.cwd, "src");
    assert!(String::from_utf8_lossy(&o.stdout).trim().ends_with("/src"));

    // Stdin piping works
    let mut stdin_req = make_req("op3", "", "jq -r '.name'");
    stdin_req.stdin = Some(br#"{"name":"kaishd"}"#.to_vec());
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        conf.clone(),
        Profile::ReadOnly,
        stdin_req,
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "kaishd");

    // kaish-tools-git works under ExternalExec::Deny (`git info`)
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        conf.clone(),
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

    // Path escapes fail closed
    for escape in ["cd /", "cd /v", "cd /dev", "cd ..", "cat /etc/passwd"] {
        let RunKaishReply::Completed(o) = execute_kaish(
            Arc::clone(&ws),
            conf.clone(),
            Profile::ReadOnly,
            make_req("escape", "", escape),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Completed for {escape}");
        };
        assert_ne!(o.exit_code, 0, "escape `{escape}` must fail closed!");
        assert_eq!(o.cwd, "", "escape `{escape}` must not mutate cwd");
    }

    // Symlink outside root fails closed
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), "nope").unwrap();
    symlink(outside.path().join("secret"), ws.root_path().join("link-out")).unwrap();
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        conf.clone(),
        Profile::ReadOnly,
        make_req("sym", "", "cat link-out"),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_ne!(o.exit_code, 0, "symlink escape must fail closed");

    // Writes fail closed (both workspace file and /v/blobs)
    for write_cmd in ["echo pwn > pwn.txt", "echo pwn > /v/blobs/pwn.txt"] {
        let RunKaishReply::Completed(o) = execute_kaish(
            Arc::clone(&ws),
            conf.clone(),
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
        ConfinementHandle::noop_for_tests(),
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
        ConfinementHandle::noop_for_tests(),
        "checkout".into(),
        "g1".into(),
        Profile::ReadOnly,
        1,
        None,
    ));

    let StartOutcome::Running(rx1) = table.start(make_req("op-slow", "", "sleep 0.2; pwd")) else {
        panic!("expected op-slow to run");
    };

    match table.start(make_req("op-busy", "", "pwd")) {
        StartOutcome::Immediate(RunKaishReply::Rejected(rej)) => {
            assert_eq!(rej.reason, RejectReason::Busy);
        }
        _ => panic!("expected immediate Rejected(Busy)"),
    }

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

    let statuses = table.query_status(&["op-slow".into(), "op-missing".into()]);
    assert!(matches!(statuses[0].state, OpStatusState::Completed(_)));
    assert!(matches!(statuses[1].state, OpStatusState::Unknown));

    let StartOutcome::Running(mut rx_cancel) = table.start(make_req("op-cancel", "", "sleep 5"))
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

#[tokio::test]
async fn exec_profile_runs_confined_external_commands_refuses_in_place_exec_and_anchors_edits() {
    let (_dir, ws) = setup_repo();
    let table = Arc::new(OpTable::new(
        Arc::clone(&ws),
        ConfinementHandle::noop_for_tests(),
        "checkout".into(),
        "g1".into(),
        Profile::Exec,
        4,
        None,
    ));

    // 1. External command runs in Profile::Exec, and in-place `exec` is refused cleanly!
    let mut exec_req = make_req("exec-id", "", "/usr/bin/id");
    exec_req.read_only = false;
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        ConfinementHandle::noop_for_tests(),
        Profile::Exec,
        exec_req,
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0, "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("uid="));

    let mut in_place = make_req("in-place", "", "exec /bin/true");
    in_place.read_only = false;
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        ConfinementHandle::noop_for_tests(),
        Profile::Exec,
        in_place,
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_ne!(o.exit_code, 0, "in-place exec must be refused in kaishd");

    // 2. Background job must NOT mutate foreground cwd.
    let mut bg_req = make_req("bg-cd", "", "cd src && pwd");
    bg_req.read_only = false;
    bg_req.background = true;
    let RunKaishReply::Completed(o) = execute_kaish(
        Arc::clone(&ws),
        ConfinementHandle::noop_for_tests(),
        Profile::Exec,
        bg_req,
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Completed");
    };
    assert_eq!(o.exit_code, 0);
    assert_eq!(o.cwd, "", "background job must not change foreground cwd");

    // 3. Typed anchored fileRead + concurrent modification -> stale anchor refused -> re-read -> edit succeeds!
    let FileReadReply::Ok(read1) = table.file_read(&FileReadRequest {
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: String::new(),
        path: "src/hello.rs".into(),
        offset: 1,
        limit: 100,
    }).await else {
        panic!("expected file_read Ok");
    };
    let line2_anchor = read1
        .content
        .lines()
        .nth(1)
        .unwrap()
        .split('→')
        .next()
        .unwrap()
        .to_string();
    assert!(line2_anchor.starts_with("2:"), "{line2_anchor}");

    // Concurrent external modification invalidates the old line-2 anchor.
    fs::write(
        ws.root_path().join("src/hello.rs"),
        "fn main() {\n    println!(\"concurrent\");\n}\n",
    )
    .unwrap();
    let stale = table.file_edit(&FileEditRequest {
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: String::new(),
        path: "src/hello.rs".into(),
        mode: FileEditMode::Anchor {
            anchor: line2_anchor,
        },
        new_string: "    println!(\"stale\");".into(),
    }).await;
    match stale {
        FileEditReply::Rejected(rej) => assert_eq!(rej.reason, RejectReason::StaleAnchor),
        other => panic!("expected StaleAnchor refusal, got {other:?}"),
    }

    // Re-read fresh anchor and apply edit cleanly.
    let FileReadReply::Ok(read2) = table.file_read(&FileReadRequest {
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: String::new(),
        path: "src/hello.rs".into(),
        offset: 1,
        limit: 100,
    }).await else {
        panic!("expected file_read Ok");
    };
    let fresh_anchor = read2
        .content
        .lines()
        .nth(1)
        .unwrap()
        .split('→')
        .next()
        .unwrap()
        .to_string();
    let FileEditReply::Ok(_) = table.file_edit(&FileEditRequest {
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: String::new(),
        path: "src/hello.rs".into(),
        mode: FileEditMode::Anchor {
            anchor: fresh_anchor,
        },
        new_string: "    println!(\"updated\");".into(),
    }).await else {
        panic!("expected fresh anchored edit to succeed");
    };
    assert!(
        fs::read_to_string(ws.root_path().join("src/hello.rs"))
            .unwrap()
            .contains("updated")
    );

    // 4. Confined file_write succeeds inside root and refuses root escapes.
    let FileWriteReply::Ok(w) = table.file_write(&FileWriteRequest {
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: "src".into(),
        path: "new_mod.rs".into(),
        content: b"pub const X: u32 = 7;\n".to_vec(),
    }).await else {
        panic!("expected file_write Ok");
    };
    assert_eq!(w.path, "src/new_mod.rs");
    assert!(matches!(
        table.file_write(&FileWriteRequest {
            workspace: "checkout".into(),
            generation: "g1".into(),
            cwd: String::new(),
            path: "../escape.rs".into(),
            content: b"nope".to_vec(),
        }).await,
        FileWriteReply::Rejected(_)
    ));
}

#[tokio::test]
async fn read_artifact_chunks_regular_files_and_rejects_escapes() {
    use kaijutsu_types::kaishd::{ReadArtifactReply, ReadArtifactRequest};

    let (dir, ws) = setup_repo();
    let payload: Vec<u8> = (0u8..=255).cycle().take(1000).collect();
    fs::write(dir.path().join("build.bin"), &payload).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    fs::write(&secret, b"nope").unwrap();
    symlink(&secret, dir.path().join("link.bin")).unwrap();

    let conf = ConfinementHandle::noop_for_tests();
    let table = OpTable::new(ws, conf, "checkout".into(), "g1".into(), Profile::ReadOnly, 2, None);

    // Multi-chunk read reconstructs exact payload.
    let mut got = Vec::new();
    let mut offset = 0u64;
    loop {
        let ReadArtifactReply::Ok(chunk) = table.read_artifact(&ReadArtifactRequest {
            workspace: "checkout".into(),
            generation: "g1".into(),
            cwd: String::new(),
            path: "build.bin".into(),
            offset,
            max_bytes: 300,
        }).await else {
            panic!("expected read_artifact Ok at offset {offset}");
        };
        assert_eq!(chunk.path, "build.bin");
        assert_eq!(chunk.total_bytes, payload.len() as u64);
        offset += chunk.data.len() as u64;
        got.extend_from_slice(&chunk.data);
        if chunk.eof {
            break;
        }
    }
    assert_eq!(got, payload);

    // Symlink escape and parent traversal are rejected.
    for bad in ["link.bin", "../escape.bin", ""] {
        assert!(
            matches!(
                table.read_artifact(&ReadArtifactRequest {
                    workspace: "checkout".into(),
                    generation: "g1".into(),
                    cwd: String::new(),
                    path: bad.into(),
                    offset: 0,
                    max_bytes: 64,
                }).await,
                ReadArtifactReply::Rejected(_)
            ),
            "expected rejection for {bad:?}"
        );
    }

    // Offset past EOF is rejected.
    assert!(matches!(
        table.read_artifact(&ReadArtifactRequest {
            workspace: "checkout".into(),
            generation: "g1".into(),
            cwd: String::new(),
            path: "build.bin".into(),
            offset: (payload.len() as u64) + 1,
            max_bytes: 64,
        }).await,
        ReadArtifactReply::Rejected(_)
    ));

    // max_bytes == 0 uses the default chunk cap and returns the full small file.
    let ReadArtifactReply::Ok(all) = table.read_artifact(&ReadArtifactRequest {
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: String::new(),
        path: "build.bin".into(),
        offset: 0,
        max_bytes: 0,
    }).await else {
        panic!("expected max_bytes == 0 Ok");
    };
    assert_eq!(all.data, payload);
    assert!(all.eof);

    // 0-byte file returns empty payload with eof == true.
    fs::write(dir.path().join("empty.bin"), b"").unwrap();
    let ReadArtifactReply::Ok(empty) = table.read_artifact(&ReadArtifactRequest {
        workspace: "checkout".into(),
        generation: "g1".into(),
        cwd: String::new(),
        path: "empty.bin".into(),
        offset: 0,
        max_bytes: 64,
    }).await else {
        panic!("expected 0-byte file Ok");
    };
    assert!(empty.data.is_empty());
    assert_eq!(empty.total_bytes, 0);
    assert!(empty.eof);

    // FIFO is rejected rather than blocking or reading a non-regular file.
    let fifo_path = dir.path().join("pipe.fifo");
    let rc = std::process::Command::new("mkfifo").arg(&fifo_path).status().unwrap();
    assert!(rc.success(), "mkfifo failed");
    assert!(matches!(
        table.read_artifact(&ReadArtifactRequest {
            workspace: "checkout".into(),
            generation: "g1".into(),
            cwd: String::new(),
            path: "pipe.fifo".into(),
            offset: 0,
            max_bytes: 64,
        }).await,
        ReadArtifactReply::Rejected(_)
    ));

    // Workspace and generation mismatches are rejected loudly.
    for (ws_label, gen_label) in [("other", "g1"), ("checkout", "g2")] {
        assert!(matches!(
            table.read_artifact(&ReadArtifactRequest {
                workspace: ws_label.into(),
                generation: gen_label.into(),
                cwd: String::new(),
                path: "build.bin".into(),
                offset: 0,
                max_bytes: 64,
            }).await,
            ReadArtifactReply::Rejected(r) if r.reason == RejectReason::WorkspaceMismatch
        ));
    }
}

#[test]
fn verify_kernel_isolation_rejects_overlap_and_readable_ring0_files() {
    use std::path::Path;

    let ws = tempfile::tempdir().unwrap();
    let kd = tempfile::tempdir().unwrap();
    fn targets<'a>(
        d: Option<&'a Path>,
        c: Option<&'a Path>,
        a: Option<&'a Path>,
        h: Option<&'a Path>,
    ) -> crate::IsolationTargets<'a> {
        crate::IsolationTargets {
            kernel_data_dir: d,
            kernel_config_dir: c,
            auth_db: a,
            host_key: h,
            forbid_paths: &[],
        }
    }

    // Empty separate directory passes when same-UID is explicitly allowed for tests.
    crate::verify_kernel_isolation(ws.path(), &targets(Some(kd.path()), None, None, None), Profile::Exec, false, true).unwrap();

    // Same UID fails loudly unless explicitly allowed.
    let uid_err = crate::verify_kernel_isolation(ws.path(), &targets(Some(kd.path()), None, None, None), Profile::Exec, false, false)
        .expect_err("same-UID directory must fail isolation check");
    assert!(uid_err.to_string().contains("kaijutsu-work"), "{uid_err}");

    // Empty, relative, and nonexistent paths fail loudly.
    for bad in [Path::new(""), Path::new("relative/dir"), Path::new("/nonexistent-kaishd-isolation-dir")] {
        assert!(
            crate::verify_kernel_isolation(ws.path(), &targets(Some(bad), None, None, None), Profile::Exec, false, true).is_err(),
            "expected failure for {bad:?}"
        );
    }

    // Overlapping directory fails under Exec unless explicitly opted out.
    assert!(crate::verify_kernel_isolation(kd.path(), &targets(Some(kd.path()), None, None, None), Profile::Exec, false, true).is_err());
    assert!(crate::verify_kernel_isolation(kd.path(), &targets(Some(kd.path()), None, None, None), Profile::Exec, true, true).is_ok());

    // Any readable Ring 0 file fails under Exec (including config-writes.toml and mcp.toml).
    for rel in [
        "kernel.db",
        "kernel/kernel.db",
        "auth.db",
        "host_key",
        "config-writes.toml",
        "mcp.toml",
        "rc/actor/authority.toml",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"secret").unwrap();
        let err = crate::verify_kernel_isolation(ws.path(), &targets(Some(dir.path()), None, None, None), Profile::Exec, false, true)
            .expect_err(&format!("readable {rel} must fail isolation check"));
        assert!(err.to_string().contains("kaijutsu-work"), "{err}");
    }

    // Separate --auth-db, --host-key, --kernel-config-dir, and --forbid-path are checked too.
    let separate = tempfile::tempdir().unwrap();
    let auth_db = separate.path().join("custom-auth.db");
    fs::write(&auth_db, b"secret").unwrap();
    assert!(crate::verify_kernel_isolation(ws.path(), &targets(None, None, Some(&auth_db), None), Profile::Exec, false, true).is_err());
    let link = separate.path().join("auth_link");
    symlink(&auth_db, &link).unwrap();
    let sym_err = crate::verify_kernel_isolation(ws.path(), &targets(None, None, Some(&link), None), Profile::Exec, false, true)
        .expect_err("symlinked Ring 0 path must fail");
    assert!(sym_err.to_string().contains("symlink"), "{sym_err}");

    let cfg_dir = tempfile::tempdir().unwrap();
    fs::write(cfg_dir.path().join("mcp.toml"), b"[servers]").unwrap();
    assert!(crate::verify_kernel_isolation(ws.path(), &targets(None, Some(cfg_dir.path()), None, None), Profile::Exec, false, true).is_err());

    // Workspace writability check succeeds on temp dir and fails loudly on missing/non-dir path.
    crate::check_workspace_writable(ws.path()).unwrap();
    assert!(crate::check_workspace_writable(&ws.path().join("missing")).is_err());
}

/// A readable tree holding a writable root, a hidden directory and a hidden file.
struct Mounted {
    _dir: tempfile::TempDir,
    base: std::path::PathBuf,
    ws: Arc<Workspace>,
}

fn mounted() -> Mounted {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    for sub in ["work/src", "keys", "docs", "scratch"] {
        fs::create_dir_all(base.join(sub)).unwrap();
    }
    fs::write(base.join("work/src/a.txt"), "in root\n").unwrap();
    fs::write(base.join("docs/guide.txt"), "readable\n").unwrap();
    fs::write(base.join("keys/id"), "SECRET\n").unwrap();
    fs::write(base.join("token"), "SECRET\n").unwrap();
    symlink(base.join("keys/id"), base.join("work/to-secret")).unwrap();
    symlink(base.join("keys"), base.join("docs/to-keys")).unwrap();
    symlink("guide.txt", base.join("docs/to-guide")).unwrap();
    symlink(base.join("docs/guide.txt"), base.join("work/to-guide")).unwrap();
    let ws = Workspace::with_mounts(
        &base.join("work"),
        &MountSpec {
            read_only: vec![base.clone()],
            read_write: vec![base.join("scratch")],
            hidden: vec![base.join("keys"), base.join("token")],
        },
        false,
    )
    .unwrap();
    Mounted { _dir: dir, base, ws: Arc::new(ws) }
}

async fn sh(ws: &Arc<Workspace>, read_only: bool, program: &str) -> (i64, String) {
    let mut req = make_req("m", "", program);
    req.read_only = read_only;
    match execute_kaish(
        Arc::clone(ws),
        ConfinementHandle::noop_for_tests(),
        Profile::Exec,
        req,
        CancellationToken::new(),
    )
    .await
    {
        RunKaishReply::Completed(o) => (
            o.exit_code.into(),
            format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
        ),
        other => panic!("expected Completed for {program}, got {other:?}"),
    }
}

#[tokio::test]
async fn read_only_mounts_are_read_and_not_written() {
    let m = mounted();
    let b = m.base.display();
    for (program, want) in [
        (format!("cat {b}/docs/guide.txt"), "readable"),
        (format!("cat {b}/docs/to-guide"), "readable"),
        ("cat to-guide".to_string(), "readable"),
        ("cat ../docs/guide.txt".to_string(), "readable"),
        (format!("ls {b}/docs"), "guide.txt"),
        (format!("grep -r readable {b}/docs"), "readable"),
    ] {
        let (code, out) = sh(&m.ws, false, &program).await;
        assert!(code == 0 && out.contains(want), "{program}: {code} {out}");
    }
    for program in [
        format!("echo x > {b}/docs/new.txt"),
        format!("echo x > {b}/docs/guide.txt"),
        format!("echo x >> {b}/docs/guide.txt"),
        format!("rm {b}/docs/guide.txt"),
        format!("mkdir {b}/docs/sub"),
        format!("mv {b}/docs/guide.txt {b}/work/stolen.txt"),
        format!("touch {b}/docs/guide.txt"),
        "echo x > to-guide".to_string(),
    ] {
        let (code, out) = sh(&m.ws, false, &program).await;
        assert_ne!(code, 0, "{program} must be refused: {out}");
    }
    assert_eq!(fs::read_to_string(m.base.join("docs/guide.txt")).unwrap(), "readable\n");
    assert!(!m.base.join("docs/new.txt").exists() && !m.base.join("docs/sub").exists());
}

#[tokio::test]
async fn the_longest_mount_decides_where_writes_land() {
    let m = mounted();
    let b = m.base.display();
    for program in ["echo x > src/b.txt".to_string(), format!("echo x > {b}/scratch/c.txt")] {
        let (code, out) = sh(&m.ws, false, &program).await;
        assert_eq!(code, 0, "{program}: {out}");
    }
    assert!(m.base.join("work/src/b.txt").exists() && m.base.join("scratch/c.txt").exists());
    for program in ["echo x > src/d.txt".to_string(), format!("echo x > {b}/scratch/d.txt")] {
        let (code, _) = sh(&m.ws, true, &program).await;
        assert_ne!(code, 0, "{program} must be refused on a read-only call");
    }
    let (code, out) = sh(&m.ws, true, "/usr/bin/true").await;
    assert_ne!(code, 0, "a read-only call on an exec provider must refuse native execution: {out}");
    let (code, _) = sh(&m.ws, false, &format!("cd {b}/docs")).await;
    assert_ne!(code, 0, "cd stays inside the root");
}

#[tokio::test]
async fn read_only_request_on_exec_provider_allows_reads_but_not_native_exec_or_writes() {
    let m = mounted();
    let (code, out) = sh(&m.ws, false, "/usr/bin/id").await;
    assert_eq!(code, 0, "native command failed in Exec mode: {out}");
    assert!(out.contains("uid="), "{out}");
    let (code, out) = sh(&m.ws, true, "/usr/bin/id").await;
    assert_ne!(code, 0, "read-only request ran the native command: {out}");
    assert!(!out.contains("uid="), "{out}");

    let (code, out) = sh(&m.ws, true, "cat src/a.txt").await;
    assert_eq!(code, 0, "read-only request could not read the file: {out}");
    assert_eq!(out.trim(), "in root");
    let write = "echo changed > src/a.txt";
    let (code, out) = sh(&m.ws, true, write).await;
    assert_ne!(code, 0, "read-only request wrote the file: {out}");
    let path = m.base.join("work/src/a.txt");
    assert_eq!(fs::read_to_string(&path).unwrap(), "in root\n");
    let (code, out) = sh(&m.ws, false, write).await;
    assert_eq!(code, 0, "write control failed in Exec mode: {out}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "changed\n");
}

#[tokio::test]
async fn initial_cwd_uses_the_provider_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("project docs")).unwrap();
    fs::create_dir(root.join("hidden")).unwrap();
    fs::write(root.join("notes.txt"), "notes\n").unwrap();
    symlink("project docs", root.join("alias")).unwrap();
    let spec = MountSpec { hidden: vec![root.join("hidden")], ..Default::default() };
    let ws = Arc::new(Workspace::with_mounts(&root, &spec, false).unwrap());
    let run = |cwd: &str| {
        execute_kaish(
            Arc::clone(&ws),
            ConfinementHandle::noop_for_tests(),
            Profile::Exec,
            make_req("cwd", cwd, "pwd"),
            CancellationToken::new(),
        )
    };

    let RunKaishReply::Completed(o) = run("./project docs/").await else {
        panic!("expected a directory under the export to be accepted");
    };
    assert_eq!(o.exit_code, 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(o.cwd, "project docs");
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), root.join("project docs").display().to_string());

    for cwd in ["/work/project", "../project", "missing", "notes.txt", "hidden", "alias"] {
        let reply = run(cwd).await;
        assert!(matches!(&reply, RunKaishReply::Rejected(r) if r.reason == RejectReason::InvalidCwd), "{cwd}: {reply:?}");
    }
}

#[tokio::test]
async fn hidden_paths_refuse_every_route_to_them() {
    let m = mounted();
    let b = m.base.display();
    for program in [
        format!("cat {b}/keys/id"),
        format!("ls {b}/keys"),
        format!("cat {b}/token"),
        format!("cat {b}/docs/../keys/id"),
        "cat to-secret".to_string(),
        format!("cat {b}/docs/to-keys/id"),
        format!("ls {b}/docs/to-keys/"),
        format!("cp {b}/keys/id src/copy"),
        "cp to-secret src/copy".to_string(),
        format!("grep -r --cross-mounts SECRET {b}"),
        format!("echo x > {b}/keys/new"),
        format!("rm -r {b}/keys"),
        format!("[[ -r {b}/token ]]"),
    ] {
        let (code, out) = sh(&m.ws, false, &program).await;
        assert_ne!(code, 0, "{program} must be refused: {out}");
        assert!(!out.contains("SECRET\n"), "{program} leaked: {out}");
    }
    assert!(!m.base.join("work/src/copy").exists());
    assert_eq!(fs::read_to_string(m.base.join("keys/id")).unwrap(), "SECRET\n");
}

#[tokio::test]
async fn a_directory_that_holds_a_mount_is_not_moved_or_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("app/secrets")).unwrap();
    fs::write(root.join("app/secrets/key"), "SECRET").unwrap();
    fs::write(root.join("app/main.rs"), "x").unwrap();
    let spec = MountSpec { hidden: vec![root.join("app/secrets"), root.join("later")], ..Default::default() };
    let ws = Arc::new(Workspace::with_mounts(&root, &spec, false).unwrap());
    for program in ["mv app moved", "rm -r app", "echo x > later", "mkdir later"] {
        let (code, out) = sh(&ws, false, program).await;
        assert_ne!(code, 0, "{program} must be refused: {out}");
    }
    assert!(root.join("app/main.rs").exists() && root.join("app/secrets/key").exists());
    assert!(!root.join("later").exists());
}

#[tokio::test]
async fn typed_file_calls_follow_the_mounts() {
    use kaijutsu_types::kaishd::{ReadArtifactReply, ReadArtifactRequest};
    let m = mounted();
    let at = |p: &str| m.base.join(p).display().to_string();
    let read = |path: String| FileReadRequest {
        workspace: "w".into(),
        generation: "g".into(),
        cwd: String::new(),
        path,
        offset: 1,
        limit: 10,
    };
    let write = |path: String| FileWriteRequest {
        workspace: "w".into(),
        generation: "g".into(),
        cwd: String::new(),
        path,
        content: b"x".to_vec(),
    };

    let FileReadReply::Ok(ok) = m.ws.file_read_hashline(&read(at("docs/guide.txt"))).await else {
        panic!("a read-only mount must be readable");
    };
    assert!(ok.content.contains("readable"));
    assert_eq!(ok.path, at("docs/guide.txt"), "outside the root a reply names the absolute path");
    for path in [at("keys/id"), at("token"), "to-secret".into(), at("docs/to-keys/id")] {
        assert!(matches!(m.ws.file_read_hashline(&read(path.clone())).await, FileReadReply::Rejected(_)), "{path}");
        let artifact = ReadArtifactRequest {
            workspace: "w".into(),
            generation: "g".into(),
            cwd: String::new(),
            path: path.clone(),
            offset: 0,
            max_bytes: 64,
        };
        assert!(matches!(m.ws.read_artifact_chunk(&artifact).await, ReadArtifactReply::Rejected(_)), "{path}");
    }
    assert!(matches!(m.ws.file_write_confined(&write(at("scratch/t"))).await, FileWriteReply::Ok(_)));
    for path in [at("docs/t"), at("keys/t"), "to-guide".into()] {
        assert!(matches!(m.ws.file_write_confined(&write(path.clone())).await, FileWriteReply::Rejected(_)), "{path}");
    }
    let edit = FileEditRequest {
        workspace: "w".into(),
        generation: "g".into(),
        cwd: String::new(),
        path: at("docs/guide.txt"),
        mode: FileEditMode::OldString { old_string: "readable".into(), replace_all: false },
        new_string: "changed".into(),
    };
    assert!(matches!(m.ws.file_edit_confined(&edit).await, FileEditReply::Rejected(_)));
    assert_eq!(fs::read_to_string(m.base.join("docs/guide.txt")).unwrap(), "readable\n");
}

#[test]
fn mount_options_refuse_mistakes_and_guarded_paths() {
    let m = mounted();
    let open = |spec: MountSpec| Workspace::with_mounts(&m.base.join("work"), &spec, false);
    assert!(open(MountSpec { read_only: vec!["docs".into()], ..Default::default() }).is_err(), "relative");
    assert!(open(MountSpec { read_only: vec![m.base.join("nope")], ..Default::default() }).is_err(), "missing");
    assert!(open(MountSpec { hidden: vec![m.base.join("work")], ..Default::default() }).is_err(), "hides the root");

    let keys = m.base.join("keys");
    let targets = crate::IsolationTargets {
        kernel_data_dir: Some(&keys),
        kernel_config_dir: None,
        auth_db: None,
        host_key: None,
        forbid_paths: &[],
    };
    targets.check_not_mounted(&m.ws).unwrap();
    let shown = open(MountSpec { read_only: vec![m.base.clone()], ..Default::default() }).unwrap();
    let err = targets.check_not_mounted(&shown).unwrap_err().to_string();
    assert!(err.contains("--hide"), "{err}");
}

#[tokio::test]
async fn a_path_a_mount_refuses_has_no_real_path() {
    use kaish_kernel::KernelBackend;
    let m = mounted();
    let backend = m.ws.backend(true);
    assert_eq!(backend.resolve_real_path(&m.base.join("docs")), Some(m.base.join("docs")));
    for path in ["keys", "docs/to-keys", "docs/to-keys/id", "work/to-secret"] {
        assert_eq!(backend.resolve_real_path(&m.base.join(path)), None, "{path}");
    }
    let spec = MountSpec { read_only: vec!["/".into()], ..Default::default() };
    let ws = Workspace::with_mounts(&m.base.join("work"), &spec, false).unwrap();
    assert!(ws.backend(true).stat("/etc".as_ref()).await.is_ok());
    assert!(ws.backend(true).list("/proc/self".as_ref()).await.is_err(), "another filesystem");
    assert_eq!(ws.backend(true).resolve_real_path("/proc/self".as_ref()), None);
}

/// `rm` and `kaish-trash` work on host paths no mount rule sees. The check is on
/// the trash being absent, because kaish trashes nothing under the temp
/// directory these fixtures use.
#[tokio::test]
async fn there_is_no_trash_to_reach_around_the_mounts() {
    let m = mounted();
    for read_only in [false, true] {
        let (code, out) = sh(&m.ws, read_only, "kaish-trash list").await;
        assert!(code != 0 && out.contains("not available"), "{code} {out}");
    }
}

#[tokio::test]
async fn nothing_is_moved_across_into_a_protected_mount() {
    let m = mounted();
    let b = m.base.display();
    for program in [
        format!("mv src/a.txt {b}/keys/x"),
        format!("mv src/a.txt {b}/docs/x"),
        format!("cp src/a.txt {b}/docs/x"),
        format!("touch {b}/keys/id"),
    ] {
        let (code, out) = sh(&m.ws, false, &program).await;
        assert_ne!(code, 0, "{program}: {out}");
    }
    assert!(m.base.join("work/src/a.txt").exists());
    assert!(!m.base.join("keys/x").exists() && !m.base.join("docs/x").exists());
    let (code, out) = sh(&m.ws, false, &format!("mv src/a.txt {b}/scratch/moved")).await;
    assert!(code == 0 && m.base.join("scratch/moved").exists(), "{code} {out}");
}

#[tokio::test]
async fn hiding_inside_the_root_covers_reads_cd_and_the_source_head() {
    let (dir, _) = setup_repo();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("private")).unwrap();
    fs::write(root.join("private/key"), "SECRET\n").unwrap();
    symlink("src/hello.rs", root.join("hello")).unwrap();
    let spec = MountSpec { hidden: vec![root.join(".git"), root.join("private")], ..Default::default() };
    let ws = Arc::new(Workspace::with_mounts(&root, &spec, false).unwrap());
    for program in ["cat private/key", "cd private", "[[ -e private/key ]]", "grep -r SECRET ."] {
        let (code, out) = sh(&ws, false, program).await;
        assert!(code != 0 && !out.contains("SECRET\n"), "{program}: {code} {out}");
    }
    let (code, out) = sh(&ws, false, "cat hello").await;
    assert!(code == 0 && out.contains("println"), "a link inside the root is followed: {code} {out}");

    let run = |cwd: &'static str| {
        execute_kaish(
            Arc::clone(&ws),
            ConfinementHandle::noop_for_tests(),
            Profile::ReadOnly,
            make_req("h", cwd, "pwd"),
            CancellationToken::new(),
        )
    };
    let RunKaishReply::Completed(o) = run("").await else { panic!("expected Completed") };
    assert_eq!(o.source_head, None, "a hidden .git names no revision");
    assert!(matches!(run("private").await, RunKaishReply::Rejected(r) if r.reason == RejectReason::InvalidCwd));
}

#[tokio::test]
async fn hiding_a_path_that_does_not_exist_yet_follows_links_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    fs::create_dir(base.join("real")).unwrap();
    symlink(base.join("real"), base.join("alias")).unwrap();
    symlink("real/dangling-target", base.join("dangling")).unwrap();
    let spec = MountSpec { hidden: vec![base.join("alias/new"), base.join("dangling")], ..Default::default() };
    let ws = Arc::new(Workspace::with_mounts(&base, &spec, false).unwrap());
    for program in ["echo x > real/new", "echo x > real/dangling-target"] {
        let (code, out) = sh(&ws, false, program).await;
        assert_ne!(code, 0, "{program}: {out}");
    }
}

#[tokio::test]
async fn create_new_is_exclusive_and_a_fifo_does_not_hang_a_write() {
    use kaish_kernel::{BackendError, KernelBackend, WriteMode};
    let (dir, ws) = setup_repo();
    let backend = ws.backend(false);
    // The loser of a race must be told so, never overwrite the winner.
    for round in 0..300 {
        let new = ws.root_path().join(format!("new-{round}"));
        let start = Arc::new(std::sync::Barrier::new(2));
        let wins: usize = [b"a", b"b"]
            .map(|body| {
                let (ws, new, start) = (Arc::clone(&ws), new.clone(), Arc::clone(&start));
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
                    let backend = ws.backend(false);
                    start.wait();
                    usize::from(rt.block_on(backend.write(&new, body, WriteMode::CreateNew)).is_ok())
                })
            })
            .into_iter()
            .map(|t| t.join().unwrap())
            .sum();
        assert_eq!(wins, 1, "round {round}");
    }
    // A dangling link makes a check-then-write say "absent" where O_EXCL refuses.
    symlink("nowhere", dir.path().join("dangling")).unwrap();
    let link = ws.root_path().join("dangling");
    let refused = backend.write(&link, b"x", WriteMode::CreateNew).await;
    assert!(matches!(refused, Err(BackendError::AlreadyExists(_))), "{refused:?}");

    let fifo = dir.path().join("pipe");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let (tx, rx) = std::sync::mpsc::channel();
    let path = ws.root_path().join("pipe");
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let _ = tx.send(rt.block_on(ws.backend(false).write(&path, b"x", WriteMode::Overwrite)).is_err());
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true), "a write to a FIFO must be refused at once");
}
