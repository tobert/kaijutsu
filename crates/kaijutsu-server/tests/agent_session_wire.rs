//! `kj session attach` over the wire: the kernel owns the binding between an
//! agent session and its context, so a second attach finds the first
//! context, and the binding survives a kernel restart.

mod common;
use common::*;

use kaijutsu_client::KernelHandle;
use kaijutsu_types::ContextId;

fn attach_argv(session: &str, extra: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = ["session", "attach", "--agent", "claude-code", "--session", session, "--character", PERFORMER]
        .map(String::from)
        .to_vec();
    argv.extend(extra.iter().map(|a| a.to_string()));
    argv
}

/// Run `kj session attach` from the kernel's only root console, and return
/// its `.data`.
async fn attach(kernel: &KernelHandle, session: &str, extra: &[&str]) -> serde_json::Value {
    let contexts = kernel.list_contexts().await.unwrap();
    let root = kaijutsu_client::choose_parent(None, &contexts).unwrap();
    let result = kernel.execute_kj_quiet(root.context_id, &attach_argv(session, extra)).await.expect("executeKj");
    assert_eq!(result.exit_code, 0, "kj session attach: {}", result.stderr);
    result.data.expect("kj session attach returns data")
}

fn id(value: &serde_json::Value) -> ContextId {
    ContextId::parse(value.as_str().expect("an id string")).unwrap()
}

/// Falsified by creating a context per attach, or by keeping the binding in
/// memory only.
#[test]
fn a_session_attaches_to_one_context_across_calls_and_a_restart() {
    run_local(|| async {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let server = start_state_dir_server(state_dir.clone()).await;

        let (first, hub_or_console) = {
            let client = connect_client(server.addr).await;
            let (kernel, _) = client.bind_kernel().await.unwrap();
            let first = attach(&kernel, "wire-sess-0001", &["--cwd", "/no/such/dir/proj"]).await;
            assert_eq!(first["created"], true, "{first}");
            let again = attach(&kernel, "wire-sess-0001", &[]).await;
            assert_eq!(again["created"], false, "{again}");
            assert_eq!(again["context_id"], first["context_id"], "the second attach finds the first context");

            let contexts = kernel.list_contexts().await.unwrap();
            let sessions: Vec<_> = contexts.iter().filter(|c| c.label.starts_with("cc-proj-wire-ses")).collect();
            assert_eq!(sessions.len(), 1, "one context for the session: {sessions:?}");
            assert!(sessions[0].is_mcp_session, "the kernel reports the bound context as a session");
            let parent = id(&first["parent"]);
            (first, parent)
        };

        let addr = {
            server.stop().await;
            start_server_with_state_dir(state_dir).await
        };
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let after = attach(&kernel, "wire-sess-0001", &[]).await;
        assert_eq!(after["created"], false, "the binding survives a restart: {after}");
        assert_eq!(after["context_id"], first["context_id"]);
        assert_eq!(id(&after["parent"]), hub_or_console);
        let contexts = kernel.list_contexts().await.unwrap();
        assert_eq!(contexts.iter().filter(|c| c.id == id(&first["context_id"])).count(), 1);
    });
}
