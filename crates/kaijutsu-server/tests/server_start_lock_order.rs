//! A second server start against a data directory a running server holds
//! must refuse before it opens `auth.db`: opening runs schema writes, and the
//! loser of the `kernel.lock` race must not have run them.

use std::time::Duration;

use kaijutsu_server::ssh::{SshServer, SshServerConfig};

#[tokio::test]
async fn a_second_start_refuses_on_kernel_lock_before_touching_auth_db() {
    let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first = SshServerConfig::ephemeral(first_listener.local_addr().unwrap().port());
    let data_dir = first.data_dir.clone().unwrap();

    let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut second = SshServerConfig::ephemeral(second_listener.local_addr().unwrap().port());
    second.data_dir = Some(data_dir);
    let other_dir = tempfile::tempdir().unwrap();
    let untouched = other_dir.path().join("auth.db");
    second.auth_db_path = Some(untouched.clone());

    tokio::task::LocalSet::new()
        .run_until(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                let _ = SshServer::new(first)
                    .run_on_listener_with_kernel_sink(first_listener, tx)
                    .await;
            });
            tokio::time::timeout(Duration::from_secs(60), rx)
                .await
                .expect("first server must come up")
                .expect("first server sent its kernel");

            let err = SshServer::new(second)
                .run_on_listener(second_listener)
                .await
                .expect_err("a second start on a held data directory must refuse");
            assert!(err.to_string().contains("kernel.lock"), "unexpected refusal: {err}");
            assert!(!untouched.exists(), "the refused start opened auth.db before taking kernel.lock");
        })
        .await;
}
