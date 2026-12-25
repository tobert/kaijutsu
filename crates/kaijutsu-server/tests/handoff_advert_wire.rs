//! Check the handoff pointer in create output and read the skill through each context's bound shell.

use crate::common::{PERFORMER, connect_client, run_local, start_server_with_kernel_handle};
use kaijutsu_client::{KernelHandle, context_create_argv, context_id_from_create_result};
use kaijutsu_kernel::mcp::{CallContext, InstanceId, KernelCallParams, ToolContent, servers::ShellServer};
use kaijutsu_kernel::seed_skills;
use kaijutsu_kernel::vfs::VfsOps;
use kaijutsu_server::SharedKernel;
use kaijutsu_types::{BlockKind, BlockQuery, ContextId, Role, SessionId};
use serde_json::{Value, json};
use std::path::Path;
use tokio_util::sync::CancellationToken;

const SKILL_PATH: &str = "/config/skills/handoff/SKILL.md";
const READ: &str = "kj skill read 'handoff'";
const LIMITS: &str = "Keep stops and permission limits in the brief itself.";

async fn create(kernel: &KernelHandle, root: ContextId, label: &str, character: &str) -> ContextId {
    let result = kernel.execute_kj_quiet(root, &context_create_argv(label, character, None)).await.unwrap();
    let context = context_id_from_create_result(&result).unwrap();
    assert!(result.data.as_ref().unwrap()["create_lifecycle"].is_null(), "{label}: {result:?}");
    context
}

async fn check_create_output(kernel: &KernelHandle, context: ContextId, advertised: bool) {
    let blocks = kernel.get_blocks(context, &BlockQuery::All).await.unwrap();
    let system_text = blocks.iter().filter(|block| (block.role, block.kind) == (Role::System, BlockKind::Text))
        .map(|block| block.content.as_str()).collect::<Vec<_>>().join("\n");
    let count = usize::from(advertised);
    assert_eq!(system_text.matches(READ).count(), count, "{system_text}");
    assert_eq!(blocks.iter().map(|block| block.content.matches(READ).count()).sum::<usize>(), count);
    if advertised {
        assert!(system_text.contains("Before rotation or transfer"), "{system_text}");
        assert!(system_text.contains("If unavailable, report the gap and still pass a brief."), "{system_text}");
        assert!(system_text.contains(LIMITS), "{system_text}");
    }
    let body = seed_skills::seed_body(SKILL_PATH).expect("embedded handoff skill");
    assert!(blocks.iter().all(|block| !block.content.contains(body.trim_end())), "create must not inject the skill body");
}

async fn bound_shell(server: &SharedKernel, context: ContextId, command: &str) -> (bool, Value) {
    let db = server.kernel_db.lock();
    let performer = db.get_context(context).unwrap().unwrap().performer.expect("context performer");
    let reviewer = db.context_holder(db.supervisor_of(context).unwrap().expect("context senpai")).unwrap();
    drop(db);
    let caller = CallContext::new(performer, context, SessionId::new(), server.kernel.id())
        .with_actor(performer, reviewer);
    let params = KernelCallParams {
        instance: InstanceId::new(ShellServer::INSTANCE),
        tool: ShellServer::TOOL.into(),
        arguments: json!({"command": command}),
    };
    let result = server.kernel.broker().call_tool(params, &caller, CancellationToken::new()).await
        .unwrap_or_else(|e| panic!("{command} through the bound shell: {e}"));
    let [ToolContent::Json(envelope)] = result.content.as_slice() else {
        panic!("expected shell envelope: {result:?}");
    };
    (result.is_error, envelope.clone())
}

#[test]
fn handoff_advert_uses_the_bound_shell_and_survives_a_missing_skill() {
    run_local(|| async {
        let (addr, server) = start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kernel.list_contexts().await.unwrap()).unwrap().context_id;
        for character in ["supervisor", "astra"] {
            let result = kernel.execute_kj_quiet(root, &["character", "create", character, "--rc", character].map(String::from)).await.unwrap();
            assert_eq!(result.exit_code, 0, "{character}: {}", result.stderr);
        }
        let supervisor = create(&kernel, root, "handoff-senpai", "supervisor").await;
        let astra = create(&kernel, root, "handoff-astra", "astra").await;
        let control = create(&kernel, root, "handoff-control", PERFORMER).await;
        for (context, advertised) in [(supervisor, true), (astra, true), (control, false)] {
            check_create_output(&kernel, context, advertised).await;
        }
        for context in [supervisor, astra, control] {
            let (error, list) = bound_shell(&server, context, "kj skill list").await;
            assert!(!error, "{list}");
            let listed = list["stdout"].as_str().expect("list stdout");
            assert!(listed.lines().any(|line| line.starts_with("handoff\t") && line.ends_with("kj://skills/handoff/SKILL.md")), "{list}");
            let (error, read) = bound_shell(&server, context, READ).await;
            assert!(!error, "{read}");
            let body = seed_skills::seed_body(SKILL_PATH).unwrap();
            assert_eq!(read["stdout"], body, "the complete skill body should reach the shell");
        }

        // Hide the entire entry so the rest of the catalog remains valid.
        server.kernel.vfs().rename(Path::new("/config/skills/handoff"), Path::new("/config/skills/.missing-handoff")).await.unwrap();
        for character in ["supervisor", "astra"] {
            let context = create(&kernel, root, &format!("{character}-without-skill"), character).await;
            check_create_output(&kernel, context, true).await;
            let (error, read) = bound_shell(&server, context, READ).await;
            assert!(error && read["stderr"].as_str().is_some_and(|text| text.contains("unknown skill")), "{read}");
        }
    });
}
