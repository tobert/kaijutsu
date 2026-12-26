//! The server refuses to start against a pre-melt `auth.db`.
//!
//! `CREATE TABLE IF NOT EXISTS` is a no-op against an existing `principals`
//! table, so without a refusal an unconverted file would open: existing
//! fingerprints would authenticate, while every path that mints a principal
//! (`kaijutsu-server init`, `add-key`) failed on the `NOT NULL username`
//! column. Refuse at boot instead, and say how to convert it.

use std::time::Duration;

use kaijutsu_server::auth_db::AuthDb;
use kaijutsu_server::ssh::{SshServer, SshServerConfig};

/// The pre-melt `principals` shape, as a deployed installation's file
/// carries it. Only the column the guard keys on has to be right.
const LEGACY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS principals (
    id BLOB NOT NULL PRIMARY KEY,
    username TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);
"#;

/// Start a server against `auth_db` and report what boot did within a
/// second: `Some(message)` when it refused, `None` when it came up and kept
/// running. Bounded on purpose — a server that starts never returns, so an
/// unbounded await would turn a broken guard into a hung test instead of a
/// failing one.
async fn boot_outcome(auth_db_path: std::path::PathBuf) -> Option<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = SshServerConfig::ephemeral(listener.local_addr().unwrap().port());
    config.auth_db_path = Some(auth_db_path);

    tokio::task::LocalSet::new()
        .run_until(async move {
            let server =
                tokio::task::spawn_local(
                    async move { SshServer::new(config).run_on_listener(listener).await },
                );
            match tokio::time::timeout(Duration::from_secs(1), server).await {
                Ok(joined) => match joined.expect("server task must not panic") {
                    Err(e) => Some(e.to_string()),
                    Ok(()) => panic!("run_on_listener returned Ok before the listener closed"),
                },
                Err(_) => None,
            }
        })
        .await
}

#[tokio::test]
async fn server_refuses_to_start_on_a_pre_melt_auth_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(LEGACY_SCHEMA)
        .unwrap();

    let msg = boot_outcome(path).await.expect(
        "a pre-melt auth.db must stop the server at boot, not later at the first \
         principal mint",
    );
    assert!(
        msg.contains("last-migrations") && msg.contains("docs/operating.md"),
        "the refusal must say where the fix is, got: {msg}"
    );
}

/// The companion: a melted database starts normally, so the guard cannot
/// pass by refusing everything.
#[tokio::test]
async fn server_starts_on_a_melted_auth_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.db");
    // `AuthDb::open` on a fresh file writes the current schema.
    drop(AuthDb::open(&path).unwrap());

    if let Some(msg) = boot_outcome(path).await {
        panic!("a melted auth.db must not stop the server, got: {msg}");
    }
}
