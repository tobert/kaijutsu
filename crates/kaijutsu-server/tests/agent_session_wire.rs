//! `kj session attach` over the wire: the kernel owns the binding between an
//! agent session and its context, so a second attach finds the first
//! context, and the binding survives a kernel restart.

use crate::common;
use common::*;

use kaijutsu_client::{AttachedSession, KernelHandle, SessionAttach};
use kaijutsu_kernel::kernel_db::ContextPlacement;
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

#[test]
fn shipped_claude_and_gemini_split_native_from_client_sessions() {
    run_local(|| async {
        let (addr, server) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kernel.list_contexts().await.unwrap()).unwrap().context_id;
        let mut placements = Vec::new();
        for (name, agent) in [("claude", "claude-code"), ("gemini", "agy")] {
            for args in [
                vec!["character", "create", name, "--rc", name, "--model", "mock/mock-model", "--max-tokens", "4096"],
                vec!["character", "slot", "set", name, "image", "mock/mock-model", "--max-tokens", "4096"],
            ] {
                let argv = args.iter().map(|word| word.to_string()).collect::<Vec<_>>();
                let result = kernel.execute_kj_quiet(root, &argv).await.unwrap();
                assert_eq!(result.exit_code, 0, "kj {}: {}\n{}", args.join(" "), result.stderr, result.stdout);
            }

            let native = create_context_as(&kernel, &format!("{name}-native"), name).await.unwrap();
            let argv = SessionAttach { agent, session: "seed-parity", character: Some(name), ..Default::default() }.argv();
            let result = kernel.execute_kj_quiet(root, &argv).await.unwrap();
            assert_eq!(result.exit_code, 0, "{name}: {}\n{}", result.stderr, result.stdout);
            let data = result.data.expect("session attach data");
            let attached = AttachedSession::from_data(&data).unwrap();
            assert!(attached.created, "{name}: {data}");
            assert!(data["create_lifecycle"].is_null(), "{name}: {data}");

            // A session binding alone does not imply client placement. This
            // fixture checks both placements for the very same character.
            #[cfg(feature = "actor-projection")]
            for (context, projected) in [(native, true), (attached.context_id, false)] {
                let argv = ["context".into(), "info".into(), context.to_hex()];
                let result = kernel.execute_kj_quiet(root, &argv).await.unwrap();
                assert_eq!(result.exit_code, 0, "kj context info: {}", result.stderr);
                let info = result.data.expect("context info returns data");
                assert_eq!(info["context_id"], context.to_hex());
                assert_eq!(info["performer_name"], name);
                if projected {
                    assert!(info["actor_instance"]["id"].is_string(), "{name}: native worker lacks an address");
                } else {
                    assert!(info["actor_instance"].is_null(), "{name}: client session has an address");
                }
            }
            let contexts = kernel.list_contexts().await.unwrap();
            let db = server.kernel_db.lock();
            let character = db.get_character_by_name(name).unwrap().unwrap();
            for (context, is_session) in [(native, false), (attached.context_id, true)] {
                let info = contexts.iter().find(|info| info.id == context).unwrap();
                assert_eq!(info.is_mcp_session, is_session);
                assert_eq!(db.get_context(context).unwrap().unwrap().performer, Some(character.principal_id));
                let placement = db.context_placement(context).unwrap();
                let mut slots = db.list_context_slots(context).unwrap().into_iter()
                    .map(|slot| (slot.role, slot.model)).collect::<Vec<_>>();
                slots.sort();
                placements.push((name, is_session, placement, slots, info.provider.clone(), info.model.clone()));
            }
        }

        // With no explicit distill slot, native creation copies the model as
        // its distill default. The session skips both but keeps the image slot.
        for (name, is_session, placement, slots, provider, model) in &placements {
            let expected = if *is_session { ContextPlacement::Client } else { ContextPlacement::Kernel };
            assert_eq!(*placement, expected, "{name}: {placements:?}");
            let roles: &[&str] = if *is_session { &["image"] } else { &["distill", "image", "model"] };
            assert_eq!(slots.iter().map(|(role, model)| (role.as_str(), model.as_str())).collect::<Vec<_>>(),
                roles.iter().map(|role| (*role, "mock-model")).collect::<Vec<_>>(), "{name}: {placement:?}");
            if *is_session {
                assert!(provider.is_empty() && model.is_empty(), "{name}: unexpected model {provider}/{model}");
            } else {
                assert_eq!((provider.as_str(), model.as_str()), ("mock", "mock-model"), "{name}");
            }
        }
    });
}

/// `--host` stamps the origin host at creation, and both wire surfaces
/// (`resolveContextLabel`, `listContexts`) carry it, durably. Falsified by
/// dropping the stamp, a surface that omits the field, or in-memory storage.
#[test]
fn attach_host_is_read_back_on_the_wire_and_survives_a_restart() {
    run_local(|| async {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let server = start_state_dir_server(state_dir.clone()).await;

        let (context_id, label) = {
            let client = connect_client(server.addr).await;
            let (kernel, _) = client.bind_kernel().await.unwrap();
            let hosted = attach(&kernel, "wire-host-0001", &["--cwd", "/no/such/dir/proj", "--host", "zorak"]).await;
            let unhosted = attach(&kernel, "wire-host-0002", &["--cwd", "/no/such/dir/proj"]).await;

            let contexts = kernel.list_contexts().await.unwrap();
            let listed = contexts.iter().find(|c| c.id == id(&hosted["context_id"])).expect("hosted context is listed");
            assert_eq!(listed.origin_host.as_deref(), Some("zorak"));
            let resolved = kernel.resolve_context_label(&listed.label).await.unwrap().expect("label resolves");
            assert_eq!(resolved.origin_host.as_deref(), Some("zorak"));

            let other = contexts.iter().find(|c| c.id == id(&unhosted["context_id"])).expect("unhosted context is listed");
            assert_eq!(other.origin_host, None, "no --host means honest absence");
            (listed.id, listed.label.clone())
        };

        server.stop().await;
        let addr = start_server_with_state_dir(state_dir).await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let resolved = kernel.resolve_context_label(&label).await.unwrap().expect("row survives the restart");
        assert_eq!(resolved.id, context_id);
        assert_eq!(resolved.origin_host.as_deref(), Some("zorak"));
    });
}
