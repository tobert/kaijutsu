use super::*;
use std::fs;
use std::os::unix::fs::symlink;

fn request(command: &str) -> Request {
    Request {
        id: "1".into(), command: command.into(), workspace: "project".into(), generation: "g1".into(),
    }
}

#[test]
fn exact_commands_and_local_policy() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut policy = Workspace::open(root.path(), false)?;
    fs::write(root.path().join(".kaishd-sentinel"), "remote\n")?;
    assert_eq!(policy.run("pwd")?, format!("{}\n", root.path().display()));
    assert_eq!(policy.run("cat .kaishd-sentinel")?, "remote\n");
    for command in ["pwd; pwd", "pwd\n", "cat ../secret", "git rev-parse HEAD --help", "$(pwd)"] {
        assert!(policy.run(command).is_err());
    }
    let git = root.path().join(".git");
    fs::create_dir_all(git.join("refs/heads"))?;
    let oid = "a".repeat(40);
    fs::write(git.join("HEAD"), &oid)?;
    assert_eq!(policy.run("git rev-parse HEAD")?, format!("{oid}\n"));
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(git.join("packed-refs"), format!("{oid} refs/heads/main\n"))?;
    assert_eq!(policy.run("git rev-parse HEAD")?, format!("{oid}\n"));
    fs::write(git.join("refs/heads/main"), "b".repeat(40))?;
    assert_eq!(policy.run("git rev-parse HEAD")?, format!("{}\n", "b".repeat(40)));
    policy.deny_git = true;
    assert!(policy.run("git rev-parse HEAD").is_err());
    Ok(())
}

#[test]
fn rejects_links_and_oversize_reads() -> Result<()> {
    let outside = tempfile::tempdir()?;
    let root = tempfile::tempdir()?;
    let policy = Workspace::open(root.path(), false)?;
    fs::write(outside.path().join("HEAD"), "a".repeat(40))?;
    symlink(outside.path(), root.path().join(".git"))?;
    let sentinel = root.path().join(".kaishd-sentinel");
    symlink(outside.path().join("HEAD"), &sentinel)?;
    assert!(policy.run("git rev-parse HEAD").is_err());
    assert!(policy.run("cat .kaishd-sentinel").is_err());
    fs::remove_file(&sentinel)?;
    fs::write(sentinel, vec![0; MAX_FRAME + 1])?;
    assert!(policy.run("cat .kaishd-sentinel").is_err());
    Ok(())
}

#[tokio::test]
async fn protocol_checks_binding_before_execution() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = Workspace::open(root.path(), false)?;
    let hello = Hello { version: 1, provider: "key".into(), workspace: "project".into(), generation: "g1".into() };
    let (stream, client) = tokio::io::duplex(MAX_FRAME);
    let task = tokio::spawn(serve(stream, hello, workspace, None));
    let mut client = BufReader::new(client);
    let hello: Hello = serde_json::from_slice(&frame(&mut client).await?.unwrap())?;
    assert_eq!(hello.provider, "key");
    client.write_all(b"ready-v1\n").await?;
    let mut stale = request("pwd");
    stale.generation = "g2".into();
    let mut wrong = request("pwd");
    wrong.workspace = "other".into();
    for (req, allowed) in [(stale, false), (wrong, false), (request("pwd"), true)] {
        send(&mut client, serde_json::to_vec(&req)?).await?;
        let reply: Reply = serde_json::from_slice(&frame(&mut client).await?.unwrap())?;
        assert_eq!(reply.id, req.id);
        assert_eq!(reply.result.is_ok(), allowed);
    }
    drop(client);
    task.await??;
    Ok(())
}

#[tokio::test]
async fn local_records_exclude_sensitive_fields_and_sink_failure_is_nonfatal() -> Result<()> {
    let root = tempfile::tempdir()?;
    let logs = tempfile::tempdir()?;
    let blocker = root.path().join(".kaishd-sentinel");
    fs::write(&blocker, "private-content")?;
    let id = "0123456789abcdef0123456789abcdef";
    for dir in [logs.path(), blocker.as_path()] {
        let workspace = Workspace::open(root.path(), false)?;
        let hello = Hello { version: 1, provider: "private-key".into(), workspace: "project".into(), generation: "g1".into() };
        let (stream, client) = tokio::io::duplex(MAX_FRAME);
        let audit = Audit::open(dir.to_owned()).unwrap();
        let task = tokio::spawn(serve(stream, hello, workspace, Some(audit)));
        let mut client = BufReader::new(client);
        assert!(frame(&mut client).await?.is_some());
        client.write_all(b"ready-v1\n").await?;
        for (cmd, correlation, allowed) in [("cat .kaishd-sentinel", id, true), ("private-command", "private-id", false), ("git rev-parse HEAD", id, false)] {
            let mut req = request(cmd);
            req.id = correlation.into();
            send(&mut client, serde_json::to_vec(&req)?).await?;
            let reply: Reply = serde_json::from_slice(&frame(&mut client).await?.unwrap())?;
            assert_eq!(reply.result.is_ok(), allowed);
        }
        drop(client);
        task.await??;
    }
    let records = fs::read_to_string(logs.path().join("logs.jsonl"))?;
    for expected in ["kaishd.registration", "kaishd.request", "request.id", id, "duration_us", "admitted", "refused", "success", "failed"] {
        assert!(records.contains(expected), "missing {expected}");
    }
    for private in ["private-", "project", ".kaishd-sentinel", "git rev-parse", "No such file", root.path().to_str().unwrap()] {
        assert!(!records.contains(private));
    }
    assert_eq!(fs::read_to_string(blocker)?, "private-content");
    Ok(())
}

#[test]
fn binding_label_limits() {
    for label in ["a", "A0_-", &"a".repeat(128)] {
        assert!(valid_label(label));
    }
    for label in ["", "a/b", "a.b", "é", "a\n", &"a".repeat(129)] {
        assert!(!valid_label(label));
    }
}

#[tokio::test]
async fn registration_requires_exact_ack_before_requests() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut early = serde_json::to_vec(&request("pwd"))?;
    early.push(b'\n');
    for bytes in [b"".as_slice(), b"ready-v1", b"ready-v1\r\n", b"ready-v2\n", &early] {
        let workspace = Workspace::open(root.path(), false)?;
        let hello = Hello { version: 1, provider: "key".into(), workspace: "project".into(), generation: "g1".into() };
        let (stream, client) = tokio::io::duplex(MAX_FRAME);
        let logs = tempfile::tempdir()?;
        let audit = Audit::open(logs.path().to_owned());
        let task = tokio::spawn(serve(stream, hello, workspace, audit));
        let mut client = BufReader::new(client);
        assert!(frame(&mut client).await?.is_some());
        client.write_all(bytes).await?;
        client.shutdown().await?;
        assert!(task.await?.is_err());
        assert!(frame(&mut client).await?.is_none());
        let records = fs::read_to_string(logs.path().join("logs.jsonl"))?;
        assert!(records.contains("kaishd.registration") && records.contains("failed"));
        assert!(!records.contains("success") && !records.contains("kaishd.request"));
    }
    Ok(())
}

#[tokio::test]
async fn frame_limit_includes_newline() {
    let mut bytes = vec![b'x'; MAX_FRAME];
    assert!(frame(&mut bytes.as_slice()).await.is_err());
    bytes[MAX_FRAME - 1] = b'\n';
    assert!(frame(&mut bytes.as_slice()).await.unwrap().is_some());
    assert!(frame(&mut &b"partial"[..]).await.is_err());
}
