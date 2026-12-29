//! A Claude Code session mirrored into its kaijutsu context, end to end: a
//! real ephemeral SSH server, a `KaijutsuMcp` connected to it, and a
//! `HookListener` fed the normalized events Claude Code's payloads adapt to.
//!
//! The mirror records the user's prompts and the model's replies and nothing
//! else. A session gets a context when its first event names it, a cleared
//! session's context is archived, and a subagent is a child context.

use crate::common;
use common::*;

use std::time::Duration;

use kaijutsu_mcp::ShellRequest;
use kaijutsu_types::{BlockKind, PrincipalId, Role};

const SID: &str = "5e55a11c-0000-4000-8000-00000000a001";
const OTHER_SID: &str = "5e55a11c-0000-4000-8000-00000000b002";

async fn shell(mcp: &kaijutsu_mcp::KaijutsuMcp, command: &str) -> rmcp::model::CallToolResult {
    mcp.shell_impl(ShellRequest { command: command.to_string(), run_in_background: false, timeout_secs: Some(30) }, None).await
}

/// `kj whoami`'s data, run through `shell`.
async fn kj_whoami(mcp: &kaijutsu_mcp::KaijutsuMcp) -> serde_json::Value {
    let out = shell(mcp, "kj whoami").await;
    let env = out.structured_content.expect("shell envelope");
    assert_eq!(env["status"], "done", "{env}");
    env["data"].clone()
}

fn user_and_model(mirrored: &[(Role, String)]) -> Vec<(Role, String)> {
    mirrored.iter().filter(|(role, _)| matches!(role, Role::User | Role::Model)).cloned().collect()
}

async fn is_archived(mcp: &kaijutsu_mcp::KaijutsuMcp, id: kaijutsu_types::ContextId) -> bool {
    remote(mcp).actor.list_contexts().await.unwrap().iter().find(|c| c.id == id).expect("the context exists").archived
}

/// Wait for the kernel to show `id` archived. A subagent's archive finishes
/// after its hook has answered; the bound only turns a lost one into a failure.
async fn await_archived(mcp: &kaijutsu_mcp::KaijutsuMcp, id: kaijutsu_types::ContextId) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while !is_archived(mcp, id).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("context {} stays live", id.short()));
}

/// Falsified by binding at startup (a session exists before the event), by
/// mirroring tool calls, or by dropping the Stop reply.
#[test]
fn the_first_prompt_binds_the_session_and_the_mirror_keeps_prompts_and_replies_only() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_eq!(bound_sessions(&mcp).await, serde_json::json!([]), "no context exists before an event names a session");

        let author = PrincipalId::for_agent_session(SID);
        assert_mirrored(&listener.handle_event(prompt(SID, "refactor the hook adapter")).await);
        let bound = remote(&mcp).bound("claude-code", SID).await.expect("the first prompt binds the session");
        let sessions = bound_sessions(&mcp).await;
        assert_eq!(sessions.as_array().unwrap().len(), 1, "{sessions}");
        assert_eq!(sessions[0]["session_id"], SID);
        assert_eq!(sessions[0]["context_id"], bound.context_id.to_hex());

        // Tool traffic writes nothing; the reply is the model's block.
        for event in [bash_before(SID), bash_after(SID)] {
            assert_mirrored(&listener.handle_event(event).await);
        }
        assert_mirrored(&listener.handle_event(stop(SID, "The adapter now maps the reply.")).await);

        // Exactly the prompt and the reply: no System note stands in for a tool call.
        let mirrored = mirrored(&mcp, bound.context_id, author).await;
        assert_eq!(
            mirrored,
            [
                (Role::User, "refactor the hook adapter".to_string()),
                (Role::Model, "The adapter now maps the reply.".to_string()),
            ],
            "{mirrored:?}"
        );
        let all = blocks(&mcp, bound.context_id).await;
        assert!(
            !all.iter().any(|b| matches!(b.kind, BlockKind::ToolCall | BlockKind::ToolResult | BlockKind::Thinking)),
            "a tool call or thinking block was mirrored: {all:#?}"
        );
    });
}

/// Falsified by reading the session id from a transcript (there is none
/// here) or by letting a call run on an unbound connection.
#[test]
fn a_tool_call_with_no_session_id_fails_with_a_clear_message() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        wait_connected(&mcp).await;

        let result = shell(&mcp, "echo hi").await;
        assert_eq!(result.is_error, Some(true), "{result:?}");
        let text = format!("{:?}", result.content);
        assert!(text.contains("no session id"), "{text}");
        assert_eq!(bound_sessions(&mcp).await, serde_json::json!([]), "a failed call binds nothing");
    });
}

/// `shell`, and so `kj whoami`, act in the context the first event bound.
#[test]
fn shell_and_whoami_act_in_the_bound_context() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "hello")).await);
        let bound = remote(&mcp).bound("claude-code", SID).await.expect("bound");

        let out = shell(&mcp, "echo from-the-session").await;
        let env = out.structured_content.expect("shell envelope");
        assert_eq!(env["status"], "done", "{env}");
        assert_eq!(env["stdout"], "from-the-session\n", "{env}");
        assert!(
            blocks(&mcp, bound.context_id).await.iter().any(|b| b.content.contains("echo from-the-session")),
            "the command ran in the session's context"
        );

        let whoami = kj_whoami(&mcp).await;
        assert_eq!(whoami["context"]["context_id"], bound.context_id.to_hex(), "{whoami}");
        assert_eq!(whoami["context"]["label"], bound.label, "{whoami}");
        assert_eq!(whoami["agent_session"]["key"], format!("claude-code/{SID}"), "{whoami}");
    });
}

/// `/clear` ends the session (`session.end`, reason `clear`, the old id) and
/// starts another (`session.start`, source `clear`, the new id). Falsified
/// by archiving "whatever is joined" instead of the ended session's context,
/// by archiving on any other reason, or by reusing the old context.
#[test]
fn clear_archives_the_ended_sessions_context_and_the_next_session_gets_a_new_one() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;

        assert_mirrored(&listener.handle_event(prompt(SID, "first session")).await);
        let first = remote(&mcp).bound("claude-code", SID).await.unwrap();
        assert_mirrored(&listener.handle_event(subagent_start(SID, "a-explore-1", "Explore")).await);
        let child = remote(&mcp).ensure_bound("claude-code", SID, Some(kaijutsu_mcp::session_binding::Subagent { id: "a-explore-1", kind: None }), false)
            .await
            .expect("the subagent is bound")
            .context_id;

        // Another reason records the end; the process exiting archives it.
        assert_mirrored(&listener.handle_event(session_end(SID, "other")).await);
        assert!(!is_archived(&mcp, first.context_id).await, "only /clear archives at the event");
        assert_mirrored(&listener.handle_event(prompt(SID, "still here")).await);

        assert_mirrored(&listener.handle_event(session_end(SID, "clear")).await);
        assert!(is_archived(&mcp, first.context_id).await, "a cleared session's context is archived at once");
        assert!(is_archived(&mcp, child).await, "and so are its subagents' contexts, not stranded live");
        assert!(remote(&mcp).bound("claude-code", SID).await.is_none(), "and its binding is dropped");

        assert_mirrored(&listener.handle_event(session_start(OTHER_SID, "clear")).await);
        assert_mirrored(&listener.handle_event(prompt(OTHER_SID, "second session")).await);
        let second = remote(&mcp).bound("claude-code", OTHER_SID).await.expect("the new session id binds");
        assert_ne!(second.context_id, first.context_id, "a new context");
        let author = PrincipalId::for_agent_session(OTHER_SID);
        let mirrored = mirrored(&mcp, second.context_id, author).await;
        assert_eq!(user_and_model(&mirrored), [(Role::User, "second session".to_string())], "{mirrored:?}");
        assert!(!is_archived(&mcp, second.context_id).await);

        // The connection acts in the new session now.
        let whoami = kj_whoami(&mcp).await;
        assert_eq!(whoami["context"]["context_id"], second.context_id.to_hex(), "{whoami}");

        // The peer registration follows: one per process, now the new session's nick.
        let nicks: Vec<String> = remote(&mcp).actor.list_peers().await.unwrap().into_iter()
            .map(|p| p.nick).filter(|n| n.starts_with("mcp/")).collect();
        assert_eq!(nicks, [format!("mcp/{}", second.label)], "the old nick does not linger");
    });
}

/// A `session.end` for another reason archives only when the process really
/// exits, and any later event proves the session lives on.
#[test]
fn a_session_end_archives_only_when_the_process_exits() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;

        assert_mirrored(&listener.handle_event(prompt(SID, "work")).await);
        let bound = remote(&mcp).bound("claude-code", SID).await.unwrap();

        assert_mirrored(&listener.handle_event(session_end(SID, "other")).await);
        assert_mirrored(&listener.handle_event(prompt(SID, "more work")).await);
        listener.archive_if_session_ended().await;
        assert!(!is_archived(&mcp, bound.context_id).await, "a later event cleared the pending archive");

        assert_mirrored(&listener.handle_event(session_end(SID, "other")).await);
        assert!(!is_archived(&mcp, bound.context_id).await, "the event alone never archives");
        listener.archive_if_session_ended().await;
        assert!(is_archived(&mcp, bound.context_id).await, "stdio closing does");
    });
}

/// A subagent is a child context whose supervisor is the session's context.
/// Falsified by writing the subagent's turns into the parent, or by
/// mirroring its prompt as a tool block.
#[test]
fn a_subagent_is_a_child_context_with_its_prompt_and_reply() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "survey the repo")).await);
        let parent = remote(&mcp).bound("claude-code", SID).await.unwrap();

        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-7f2654d6", "Explore")).await);
        assert_mirrored(&listener.handle_event(subagent_stop(SID, "agent-7f2654d6", "Explore", "Found three call sites.")).await);

        let sessions = bound_sessions(&mcp).await;
        let child = sessions
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["subagent_id"] == "agent-7f2654d6")
            .unwrap_or_else(|| panic!("the subagent is bound: {sessions}"));
        assert_eq!(child["subagent_type"], "Explore");
        let child_ctx = kaijutsu_types::ContextId::parse(child["context_id"].as_str().unwrap()).unwrap();
        assert_ne!(child_ctx, parent.context_id);

        // The kernel places the child under the session's context.
        let again = remote(&mcp)
            .actor
            .execute_kj_quiet(
                parent.context_id,
                ["session", "attach", "--agent", "claude-code", "--session", SID, "--subagent", "agent-7f2654d6"]
                    .map(String::from)
                    .to_vec(),
            )
            .await
            .unwrap();
        let data = again.data.expect("attach data");
        assert_eq!(data["created"], false, "{data}");
        assert_eq!(data["supervisor"], parent.context_id.to_hex(), "the session's context is the child's supervisor: {data}");
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "list the call sites", "agent-7f2654d6")).await);

        // A child with its reply and prompt both recorded is archived, after
        // both are written.
        await_archived(&mcp, child_ctx).await;
        let author = PrincipalId::for_agent_session(SID);
        let in_child = mirrored(&mcp, child_ctx, author).await;
        assert_eq!(
            user_and_model(&in_child),
            [
                (Role::Model, "Found three call sites.".to_string()),
                (Role::User, "list the call sites".to_string()),
            ],
            "the prompt lands after the reply: {in_child:?}"
        );
        let in_parent = mirrored(&mcp, parent.context_id, author).await;
        assert_eq!(user_and_model(&in_parent), [(Role::User, "survey the repo".to_string())], "{in_parent:?}");
        let note = in_parent
            .iter()
            .find(|(role, text)| *role == Role::System && text.starts_with("Subagent started"))
            .expect("a note in the parent");
        assert!(note.1.contains(child["label"].as_str().unwrap()), "the note names the child: {note:?}");
        assert!(
            !blocks(&mcp, child_ctx).await.iter().any(|b| matches!(b.kind, BlockKind::ToolCall | BlockKind::ToolResult)),
            "the prompt is a User block, not a tool block"
        );
    });
}

/// A background subagent's prompt arrives first, at launch: the child stays
/// live until its reply lands, then is archived. A late event for it opens
/// nothing new. Falsified by archiving on the prompt alone, or by a stray
/// event re-attaching a fresh context for a closed child.
#[test]
fn a_subagent_whose_prompt_lands_first_is_archived_after_its_reply() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "survey in the background")).await);

        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-bg000001", "Explore")).await);
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "look around", "agent-bg000001")).await);
        let bindings = subagent_bindings(&mcp, SID).await;
        assert_eq!(bindings.len(), 1, "{bindings:?}");
        let child = kaijutsu_types::ContextId::parse(bindings[0]["context_id"].as_str().unwrap()).unwrap();
        assert!(!is_archived(&mcp, child).await, "the prompt alone leaves the child live");

        assert_mirrored(&listener.handle_event(subagent_stop(SID, "agent-bg000001", "Explore", "Looked around.")).await);
        // The reply closes it.
        await_archived(&mcp, child).await;
        let author = PrincipalId::for_agent_session(SID);
        assert_eq!(
            user_and_model(&mirrored(&mcp, child, author).await),
            [(Role::User, "look around".to_string()), (Role::Model, "Looked around.".to_string())],
            "both landed before the archive"
        );

        assert_mirrored(&listener.handle_event(subagent_stop(SID, "agent-bg000001", "Explore", "again")).await);
        let bindings = subagent_bindings(&mcp, SID).await;
        assert_eq!(bindings.len(), 1, "a closed child is not re-attached: {bindings:?}");
        assert_eq!(bindings[0]["context_id"].as_str().unwrap(), child.to_hex());
    });
}

/// Claude Code's own helpers (recaps, prompt suggestions) carry no agent
/// type. Their replies share one live `misc` child, and the parent gets no
/// note per helper. Falsified by a child per helper, by a "Subagent started"
/// note for a helper, or by archiving the shared child on a helper's stop.
#[test]
fn helpers_without_an_agent_type_share_one_misc_child() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "hello")).await);
        let parent = remote(&mcp).bound("claude-code", SID).await.unwrap();

        for (id, reply) in [("a-helper-0001", "recap one"), ("a-helper-0002", "yes, do that")] {
            assert_mirrored(&listener.handle_event(helper_start(SID, id)).await);
            assert_mirrored(&listener.handle_event(helper_stop(SID, id, reply)).await);
        }

        let bindings = subagent_bindings(&mcp, SID).await;
        assert_eq!(bindings.len(), 1, "one shared child: {bindings:?}");
        assert_eq!(bindings[0]["subagent_id"], "misc");
        assert_eq!(bindings[0]["label"], format!("{}-misc", parent.label), "{bindings:?}");
        let misc = kaijutsu_types::ContextId::parse(bindings[0]["context_id"].as_str().unwrap()).unwrap();
        assert!(!is_archived(&mcp, misc).await, "the shared child stays live for the next helper");

        let author = PrincipalId::for_agent_session(SID);
        assert_eq!(
            user_and_model(&mirrored(&mcp, misc, author).await),
            [(Role::Model, "recap one".to_string()), (Role::Model, "yes, do that".to_string())]
        );
        let in_parent = mirrored(&mcp, parent.context_id, author).await;
        assert!(
            !in_parent.iter().any(|(_, text)| text.starts_with("Subagent started")),
            "no note per helper: {in_parent:?}"
        );
    });
}

/// A kernel restart drops the connection; the next event attaches again and
/// the kernel answers with the same context. Falsified by caching a binding
/// across a reconnect when the kernel forgot it, or by caching a failure.
#[test]
fn after_a_kernel_restart_the_next_event_reattaches_to_the_same_context() {
    run_local(async {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let config = kaijutsu_server::SshServerConfig::ephemeral(addr.port());
        seed_mcp_character(&config);
        let key = kaijutsu_client::KeySource::InMemory(config.root_key());
        let first_server = spawn_server(socket, config.clone());
        tokio::task::yield_now().await;

        let mcp = connect_with(addr, key, None, Some(MCP_CHARACTER));
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "before the restart")).await);
        let before = remote(&mcp).bound("claude-code", SID).await.unwrap();

        let epoch_before = remote(&mcp).actor.connection_epoch();
        first_server.abort();
        let _ = first_server.await;
        let rebound = tokio::net::TcpListener::bind(addr).await.expect("rebind the kernel's port");
        let _second_server = spawn_server(rebound, config.clone());

        // The actor reconnects on its own; the binding made on the old
        // connection is not trusted on the new one.
        let mut reconnected = false;
        for _ in 0..600 {
            if remote(&mcp).actor.connection_epoch() != epoch_before && remote(&mcp).actor.list_contexts().await.is_ok() {
                reconnected = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(reconnected, "the actor never reconnected");
        assert!(
            remote(&mcp).bound("claude-code", SID).await.is_none(),
            "a reconnect drops the cached binding so the next event attaches again"
        );

        // An event that meets the outage fails loudly and writes nothing, so
        // retry until one is mirrored.
        let mut last_note = String::new();
        let mut mirrored_after = false;
        for _ in 0..600 {
            let response = listener.handle_event(stop(SID, "after the restart")).await;
            last_note = note(&response);
            if !last_note.contains("mirror error") {
                mirrored_after = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(mirrored_after, "the session never re-attached after the restart; last note: {last_note}");

        let after = remote(&mcp).bound("claude-code", SID).await.expect("re-attached");
        assert_eq!(after.context_id, before.context_id, "the kernel answers with the same context");
        let author = PrincipalId::for_agent_session(SID);
        assert_eq!(
            user_and_model(&mirrored(&mcp, after.context_id, author).await),
            [(Role::User, "before the restart".to_string()), (Role::Model, "after the restart".to_string())]
        );
        let sessions = bound_sessions(&mcp).await;
        assert_eq!(sessions.as_array().unwrap().len(), 1, "one binding, no second context: {sessions}");
    });
}

/// A restarted kernel leaves archived contexts out of its list, so a queued
/// archive reads an absent context as finished.
#[test]
fn a_restarted_kernel_still_reads_an_archived_context_as_archived() {
    use kaijutsu_mcp::mirror_queue::MirrorSink;
    run_local(async {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let config = kaijutsu_server::SshServerConfig::ephemeral(addr.port());
        seed_mcp_character(&config);
        let key = kaijutsu_client::KeySource::InMemory(config.root_key());
        let first_server = spawn_server(socket, config.clone());
        tokio::task::yield_now().await;

        let mcp = connect_with(addr, key, None, Some(MCP_CHARACTER));
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-gone0001", "Explore")).await);
        let child = remote(&mcp).bound_subagent("claude-code", SID, "agent-gone0001").await.unwrap().context_id;
        let actor = &remote(&mcp).actor;
        assert!(!actor.is_archived(child).await.unwrap(), "a live context is not archived");
        actor.archive_context_from_parent(child).await.unwrap();
        assert!(actor.is_archived(child).await.unwrap());

        let epoch_before = actor.connection_epoch();
        first_server.abort();
        let _ = first_server.await;
        let rebound = tokio::net::TcpListener::bind(addr).await.expect("rebind the kernel's port");
        let _second_server = spawn_server(rebound, config.clone());
        tokio::time::timeout(Duration::from_secs(60), async {
            while actor.connection_epoch() == epoch_before || actor.list_contexts().await.is_err() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the actor reconnects");

        assert!(actor.is_archived(child).await.unwrap(), "an archived context reads as archived after a restart");
    });
}

/// A subagent that stops while the kernel is away keeps its reply: the write
/// and the archive wait, in order, for the connection. Falsified by writing
/// the reply on the hook path, where the failure loses it and the archive.
#[test]
fn a_reply_the_kernel_could_not_take_is_written_and_then_archived() {
    run_local(async {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let config = kaijutsu_server::SshServerConfig::ephemeral(addr.port());
        seed_mcp_character(&config);
        let key = kaijutsu_client::KeySource::InMemory(config.root_key());
        let first_server = spawn_server(socket, config.clone());
        tokio::task::yield_now().await;

        let mcp = connect_with(addr, key, None, Some(MCP_CHARACTER));
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-away0001", "Explore")).await);
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "go and look", "agent-away0001")).await);
        let child = remote(&mcp).bound_subagent("claude-code", SID, "agent-away0001").await.unwrap().context_id;

        first_server.abort();
        let _ = first_server.await;
        let actor = &remote(&mcp).actor;
        tokio::time::timeout(Duration::from_secs(60), async {
            while actor.list_contexts().await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the actor notices the kernel is gone");
        listener.handle_event(subagent_stop(SID, "agent-away0001", "Explore", "Found it.")).await;
        let rebound = tokio::net::TcpListener::bind(addr).await.expect("rebind the kernel's port");
        let _second_server = spawn_server(rebound, config.clone());

        // Reading fails until the actor is back.
        tokio::time::timeout(Duration::from_secs(60), async {
            while !actor.list_contexts().await.is_ok_and(|all| all.iter().all(|c| c.id != child || c.archived)) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the child stays live");
        let author = PrincipalId::for_agent_session(SID);
        assert_eq!(
            user_and_model(&mirrored(&mcp, child, author).await),
            [(Role::User, "go and look".to_string()), (Role::Model, "Found it.".to_string())]
        );
    });
}

/// The context is created from this process's cwd on this machine's host.
#[test]
fn a_new_context_records_this_hosts_name_and_directory() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "where am I")).await);
        let bound = remote(&mcp).bound("claude-code", SID).await.unwrap();

        let contexts = remote(&mcp).actor.list_contexts().await.unwrap();
        let info = contexts.iter().find(|c| c.id == bound.context_id).unwrap();
        let host = hostname::get().unwrap().into_string().unwrap();
        assert_eq!(info.origin_host.as_deref(), Some(host.as_str()));
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(info.cwd.as_deref().map(std::path::Path::new), Some(cwd.as_path()), "{info:?}");
        assert!(info.is_mcp_session, "the kernel reads the bound context as a session");
        assert!(bound.label.starts_with("cc-"), "the kernel chose the label: {}", bound.label);
    });
}

/// A context archived out from under a live session (`kj context archive`
/// by another player) is not written to again: the next prompt re-checks
/// the binding and the kernel gives the session a fresh context. Falsified
/// by trusting the connection's cache on a prompt.
#[test]
fn a_prompt_after_the_bound_context_is_archived_lands_in_a_fresh_context() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        let author = PrincipalId::for_agent_session(SID);

        assert_mirrored(&listener.handle_event(prompt(SID, "first turn")).await);
        let first = remote(&mcp).bound("claude-code", SID).await.expect("bound").context_id;
        remote(&mcp).actor.archive_context_from_parent(first).await.expect("archive the bound context");
        assert!(is_archived(&mcp, first).await);

        assert_mirrored(&listener.handle_event(prompt(SID, "second turn")).await);
        let second = remote(&mcp).bound("claude-code", SID).await.expect("still bound").context_id;
        assert_ne!(second, first, "the archived context is replaced");
        let texts = |m: Vec<(Role, String)>| m.into_iter().map(|(_, t)| t).collect::<Vec<_>>();
        assert!(texts(mirrored(&mcp, second, author).await).iter().any(|t| t == "second turn"));
        assert!(!texts(mirrored(&mcp, first, author).await).iter().any(|t| t == "second turn"));
    });
}

/// A bridge whose cache lost the session's subagents (a reconnect, here a
/// second bridge that only saw the session resume) still archives every
/// child on `/clear`: the kernel's bindings decide, not the cache.
/// Falsified by archiving only what this connection cached.
#[test]
fn clear_after_losing_the_cache_still_archives_the_sessions_children() {
    run_local(async {
        let server = start_server().await;
        let first = connect_mcp(&server, None);
        let first_listener = listener_for(&first);
        wait_connected(&first).await;
        assert_mirrored(&first_listener.handle_event(prompt(SID, "before")).await);
        assert_mirrored(&first_listener.handle_event(subagent_start(SID, "agent-lost0001", "Explore")).await);
        let parent = remote(&first).bound("claude-code", SID).await.unwrap().context_id;
        let child = kaijutsu_types::ContextId::parse(
            subagent_bindings(&first, SID).await[0]["context_id"].as_str().unwrap(),
        )
        .unwrap();

        let second = connect_mcp(&server, None);
        let second_listener = listener_for(&second);
        wait_connected(&second).await;
        assert_mirrored(&second_listener.handle_event(session_start(SID, "resume")).await);
        assert_mirrored(&second_listener.handle_event(session_end(SID, "clear")).await);

        assert!(is_archived(&second, child).await, "the child the cache never saw is archived");
        assert!(is_archived(&second, parent).await, "and so is the session's context");
    });
}

/// `/clear` can be the first event a connection sees: nothing has rebound the
/// session since a reconnect. Falsified by taking an empty cache to mean the
/// session was never bound.
#[test]
fn clear_as_a_connections_first_event_archives_the_session() {
    run_local(async {
        let server = start_server().await;
        let first = connect_mcp(&server, None);
        let first_listener = listener_for(&first);
        wait_connected(&first).await;
        assert_mirrored(&first_listener.handle_event(prompt(SID, "before")).await);
        assert_mirrored(&first_listener.handle_event(subagent_start(SID, "agent-lost0002", "Explore")).await);
        let parent = remote(&first).bound("claude-code", SID).await.unwrap().context_id;
        let child = remote(&first).bound_subagent("claude-code", SID, "agent-lost0002").await.unwrap().context_id;

        let second = connect_mcp(&server, None);
        let second_listener = listener_for(&second);
        wait_connected(&second).await;
        assert_mirrored(&second_listener.handle_event(session_end(SID, "clear")).await);

        assert!(is_archived(&second, child).await, "the session's child is archived");
        assert!(is_archived(&second, parent).await, "and so is its context");
        let author = PrincipalId::for_agent_session(SID);
        assert!(
            mirrored(&second, parent, author).await.iter().any(|(_, text)| text == "Session ended: clear"),
            "the end is noted in the session's context"
        );
    });
}

/// A subagent that ends without a final message (one that handed its
/// report back through a tool call) still closes: `SubagentStop` is the end,
/// with or without text. Falsified by waiting for a reply that never comes.
#[test]
fn a_subagent_that_stops_without_a_message_still_closes() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-quiet001", "general-purpose")).await);
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "do the lane", "agent-quiet001")).await);
        let child = kaijutsu_types::ContextId::parse(
            subagent_bindings(&mcp, SID).await[0]["context_id"].as_str().unwrap(),
        )
        .unwrap();

        assert_mirrored(&listener.handle_event(subagent_stop(SID, "agent-quiet001", "general-purpose", "")).await);
        // The stop closes it.
        await_archived(&mcp, child).await;
        let author = PrincipalId::for_agent_session(SID);
        let in_child = mirrored(&mcp, child, author).await;
        assert!(
            in_child.iter().any(|(role, text)| *role == Role::System && text.contains("no final message")),
            "the child says how it ended: {in_child:?}"
        );
    });
}

/// An archive slower than the hook path allows is finished after the hook has
/// answered. The archive rc script holds it until the test releases it.
/// Falsified by giving up the archive when the hook's budget runs out, or by
/// making the hook wait for it.
#[test]
fn a_slow_archive_is_finished_after_the_hook_has_answered() {
    run_local(async {
        let server = start_server().await;
        let rc = server.config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        std::fs::create_dir_all(rc.join("mcp/archive")).unwrap();
        let release = rc.join("release-archive");
        std::fs::write(
            rc.join("mcp/archive/S00-hold.kai"),
            format!(
                "touch {root}/archive-held\nwhile ! test -f {root}/release-archive; do sleep 0.05; done\n",
                root = kaijutsu_types::paths::RC_ROOT
            ),
        )
        .unwrap();
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-slow0001", "Explore")).await);
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "take your time", "agent-slow0001")).await);
        let child = kaijutsu_types::ContextId::parse(
            subagent_bindings(&mcp, SID).await[0]["context_id"].as_str().unwrap(),
        )
        .unwrap();

        let reply = listener.handle_event(subagent_stop(SID, "agent-slow0001", "Explore", "done")).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            while !rc.join("archive-held").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the archive script runs");
        assert!(!is_archived(&mcp, child).await, "the hook answered while the archive was still held");
        std::fs::write(&release, "").unwrap();
        await_archived(&mcp, child).await;
        assert_mirrored(&reply);
    });
}

/// A hook cut off by its budget after the subagent's last block is written
/// has still queued the archive. The bindings lock is held, by another
/// subagent's attach, from before the archive until after the hook returns.
/// Falsified by awaiting anything between closing the mirror and queuing.
#[test]
fn a_hook_cut_off_while_closing_a_subagent_still_archives_it() {
    run_local(async {
        let server = start_server().await;
        let rc = server.config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-first001", "Explore")).await);
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "go", "agent-first001")).await);
        let child = remote(&mcp).bound_subagent("claude-code", SID, "agent-first001").await.unwrap().context_id;
        std::fs::write(
            rc.join("mcp/create/S99-hold.kai"),
            format!(
                "while ! test -f {root}/release-create; do sleep 0.05; done\n",
                root = kaijutsu_types::paths::RC_ROOT
            ),
        )
        .unwrap();

        // The stop is polled first, so its bind has the lock and is past it
        // when the second attach takes it.
        let second = kaijutsu_mcp::session_binding::Subagent { id: "agent-second01", kind: Some("Explore") };
        let (_, attached) = tokio::join!(
            async {
                listener.handle_event(subagent_stop(SID, "agent-first001", "Explore", "done")).await;
                std::fs::write(rc.join("release-create"), "").unwrap();
            },
            remote(&mcp).ensure_bound("claude-code", SID, Some(second), false),
        );
        attached.expect("the second subagent binds once released");
        await_archived(&mcp, child).await;
    });
}

/// Claude Code resumes a finished subagent under the same agent id. Once its
/// context is archived the second run is mirrored into a new child, which is
/// archived in turn. Both a start and a tool event show the resume. Falsified
/// by treating a closed mirror as final.
#[test]
fn a_resumed_subagent_is_mirrored_and_archived_again() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        let author = PrincipalId::for_agent_session(SID);
        let id = "agent-again001";
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, id, "Explore")).await);
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "go", id)).await);
        let first = remote(&mcp).bound_subagent("claude-code", SID, id).await.unwrap().context_id;
        assert_mirrored(&listener.handle_event(subagent_stop(SID, id, "Explore", "first answer")).await);
        await_archived(&mcp, first).await;

        let mut previous = first;
        for (resume, reply) in [
            (subagent_start(SID, id, "Explore"), "second answer"),
            (bash_before_in(SID, id, "Explore"), "third answer"),
        ] {
            assert_mirrored(&listener.handle_event(resume).await);
            let bindings = subagent_bindings(&mcp, SID).await;
            let child = kaijutsu_types::ContextId::parse(bindings[0]["context_id"].as_str().unwrap()).unwrap();
            assert_ne!(child, previous, "the archived context is replaced: {bindings:?}");
            assert_mirrored(&listener.handle_event(subagent_stop(SID, id, "Explore", reply)).await);
            await_archived(&mcp, child).await;
            assert_eq!(user_and_model(&mirrored(&mcp, child, author).await), [(Role::Model, reply.to_string())]);
            previous = child;
        }
        assert_eq!(
            user_and_model(&mirrored(&mcp, first, author).await),
            [(Role::User, "go".to_string()), (Role::Model, "first answer".to_string())]
        );
    });
}

/// A resume that meets an archive already on its way to the kernel waits for
/// it, rather than writing into a context about to be archived.
#[test]
fn a_subagent_resumed_while_its_archive_runs_gets_a_new_child() {
    run_local(async {
        let server = start_server().await;
        let rc = server.config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        std::fs::create_dir_all(rc.join("mcp/archive")).unwrap();
        std::fs::write(
            rc.join("mcp/archive/S00-hold.kai"),
            format!(
                "touch {root}/archive-held\nwhile ! test -f {root}/release-archive; do sleep 0.05; done\n",
                root = kaijutsu_types::paths::RC_ROOT
            ),
        )
        .unwrap();
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        let id = "agent-again002";
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, id, "Explore")).await);
        assert_mirrored(&listener.handle_event(agent_tool_after(SID, "go", id)).await);
        let first = remote(&mcp).bound_subagent("claude-code", SID, id).await.unwrap().context_id;
        assert_mirrored(&listener.handle_event(subagent_stop(SID, id, "Explore", "first answer")).await);
        tokio::time::timeout(Duration::from_secs(60), async {
            while !rc.join("archive-held").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the archive script runs");

        let (reply, ()) = tokio::join!(listener.handle_event(subagent_start(SID, id, "Explore")), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::write(rc.join("release-archive"), "").unwrap();
        });
        assert_mirrored(&reply);
        let bindings = subagent_bindings(&mcp, SID).await;
        let child = kaijutsu_types::ContextId::parse(bindings[0]["context_id"].as_str().unwrap()).unwrap();
        assert_ne!(child, first, "{bindings:?}");
        assert!(!is_archived(&mcp, child).await, "the resumed run's context is live");
    });
}

/// A plain `kj drift push` into the session's context reaches the agent in
/// the next hook reply, once. It is written straight into the log, not
/// queued, so the bridge reads it from its context's block events.
/// Falsified by injecting only staged drifts, or by injecting one twice.
#[test]
fn an_immediate_drift_into_the_session_reaches_the_next_hook_reply_once() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "listening")).await);
        let session = remote(&mcp).bound("claude-code", SID).await.unwrap();

        let owner = as_owner().await;
        let contexts = owner.list_contexts().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &contexts).unwrap();
        let pushed = owner
            .execute_kj_quiet(root.context_id, ["drift", "push", &session.label, "look at the beat"].map(String::from).to_vec())
            .await
            .unwrap();
        assert_eq!(pushed.exit_code, 0, "drift push: {} {}", pushed.stdout, pushed.stderr);

        let mut delivered = String::new();
        for _ in 0..100 {
            delivered = note(&listener.handle_event(bash_after(SID)).await);
            if delivered.contains("look at the beat") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(delivered.contains("look at the beat"), "the drift reaches the hook reply: {delivered:?}");
        assert!(delivered.contains("[Drift from"), "named as a drift: {delivered:?}");
        let again = note(&listener.handle_event(bash_after(SID)).await);
        assert!(!again.contains("look at the beat"), "delivered once: {again:?}");
    });
}

/// `kj drift push <label> <text>` from the root context; `--stage` queues it.
async fn push_drift(mcp: &kaijutsu_mcp::KaijutsuMcp, label: &str, text: &str, stage: bool) {
    let _ = mcp;
    let owner = as_owner().await;
    let contexts = owner.list_contexts().await.unwrap();
    let root = kaijutsu_client::choose_parent(None, &contexts).unwrap();
    let mut args = vec!["drift".to_string(), "push".to_string()];
    if stage {
        args.push("--stage".to_string());
    }
    args.extend([label.to_string(), text.to_string()]);
    let pushed = owner.execute_kj_quiet(root.context_id, args).await.unwrap();
    assert_eq!(pushed.exit_code, 0, "drift push: {} {}", pushed.stdout, pushed.stderr);
}

/// Replies to `make()` events until one carries `needle`, or the wait ends.
async fn delivered_to(listener: &kaijutsu_mcp::hook_listener::HookListener, make: impl Fn() -> kaijutsu_mcp::hook_types::HookEvent, needle: &str) -> bool {
    for _ in 0..100 {
        if note(&listener.handle_event(make()).await).contains(needle) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// A subagent's tool call fires the parent's hooks. Drift for the session's
/// main context is not the subagent's to take: it waits for the main agent's
/// next hook, whether it was pushed straight or staged.
/// Falsified by draining the main context on an event that names a principal.
#[test]
fn a_subagents_tool_hook_leaves_the_main_contexts_drift_for_the_main_agent() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-drift001", "Explore")).await);
        let session = remote(&mcp).bound("claude-code", SID).await.unwrap();

        push_drift(&mcp, &session.label, "immediate-main", false).await;
        push_drift(&mcp, &session.label, "staged-main", true).await;

        for _ in 0..20 {
            let reply = note(&listener.handle_event(bash_before_in(SID, "agent-drift001", "Explore")).await);
            assert!(!reply.contains("immediate-main"), "the subagent took the main agent's drift: {reply:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut delivered = String::new();
        for _ in 0..100 {
            delivered = note(&listener.handle_event(bash_before(SID)).await);
            if delivered.contains("immediate-main") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(delivered.contains("[Drift from"), "the main agent still gets its drift: {delivered:?}");
        assert!(delivered.contains("staged-main"), "staged too: {delivered:?}");
        let again = note(&listener.handle_event(bash_before(SID)).await);
        assert!(!again.contains("immediate-main"), "delivered once: {again:?}");
    });
}

/// Drift addressed to a subagent's child context goes to that subagent's
/// hooks, not the main agent's, and not another subagent's.
/// Falsified by delivering by session rather than by principal.
#[test]
fn drift_for_a_subagents_context_reaches_that_subagents_next_hook_only() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "delegate")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-drift002", "Explore")).await);
        assert_mirrored(&listener.handle_event(subagent_start(SID, "agent-drift003", "Plan")).await);
        let bindings = subagent_bindings(&mcp, SID).await;
        let label = bindings.iter().find(|b| b["subagent_id"] == "agent-drift002").unwrap()["label"].as_str().unwrap().to_string();

        push_drift(&mcp, &label, "immediate-child", false).await;
        push_drift(&mcp, &label, "staged-child", true).await;

        for _ in 0..20 {
            assert!(!note(&listener.handle_event(bash_before(SID)).await).contains("immediate-child"), "the main agent took it");
            let other = note(&listener.handle_event(bash_before_in(SID, "agent-drift003", "Plan")).await);
            assert!(!other.contains("immediate-child"), "another subagent took it: {other:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Staged drift reaches the addressed subagent. Immediate drift into a
        // child is not delivered yet: the client watches only the joined
        // context (docs/issues.md, "Hook drift into a subagent's child").
        // Flip the immediate assertions when that is fixed.
        let mut delivered = String::new();
        for _ in 0..100 {
            delivered = note(&listener.handle_event(bash_before_in(SID, "agent-drift002", "Explore")).await);
            if delivered.contains("staged-child") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(delivered.contains("staged-child"), "the addressed subagent gets staged drift: {delivered:?}");
        assert!(!delivered.contains("immediate-child"), "immediate child drift is a known gap; if this fails, flip it: {delivered:?}");
        let again = note(&listener.handle_event(bash_before_in(SID, "agent-drift002", "Explore")).await);
        assert!(!again.contains("staged-child"), "delivered once: {again:?}");
    });
}

/// A principal with no bound child context takes nothing, binds nothing, and
/// leaves the main agent's drift queued.
/// Falsified by falling back to the main context, or by binding from a tool hook.
#[test]
fn a_principal_with_no_bound_context_takes_no_drift_and_binds_none() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        assert_mirrored(&listener.handle_event(prompt(SID, "listening")).await);
        let session = remote(&mcp).bound("claude-code", SID).await.unwrap();
        push_drift(&mcp, &session.label, "still queued", true).await;

        for _ in 0..5 {
            let reply = note(&listener.handle_event(bash_before_in(SID, "agent-unbound1", "Explore")).await);
            assert!(!reply.contains("still queued"), "{reply:?}");
        }
        assert!(subagent_bindings(&mcp, SID).await.is_empty(), "a tool hook binds nothing");
        assert!(delivered_to(&listener, || bash_before(SID), "still queued").await, "the main agent's drift was left queued");
    });
}

/// An Antigravity session is mirrored from its log: hooks only say to read.
/// Falsified by taking the prompt from the payload (a wake-up repeats it), by
/// truncating a long result, or by a fresh listener importing the log again.
#[test]
fn an_antigravity_log_is_imported_once_in_order_whatever_the_hooks_say() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript_full.jsonl");
        let long = "line of output\n".repeat(20_000);
        let wake = "<SYSTEM_MESSAGE>\ntask done\n</SYSTEM_MESSAGE>";
        let mut rows = vec![
            serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "<USER_REQUEST>\nlook\n</USER_REQUEST>"}),
            serde_json::json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "thinking": "hm", "content": "Reading.",
                "tool_calls": [{"name": "view_file", "args": {"Path": "a"}}]}),
            serde_json::json!({"step_index": 2, "source": "MODEL", "type": "VIEW_FILE", "status": "DONE", "content": long}),
            serde_json::json!({"step_index": 3, "source": "MODEL", "type": "PLANNER_RESPONSE", "content": "Done."}),
        ];
        let write = |rows: &[serde_json::Value]| {
            std::fs::write(&path, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        };
        let hook = |name: &str| {
            kaijutsu_mcp::hook_adapter::HookSource::Antigravity
                .adapt(serde_json::json!({"conversationId": SID, "hookEventName": name, "invocationNum": 0,
                    "lastUserInput": "look", "transcriptPath": path}))
                .expect("an Antigravity event")
        };

        write(&rows);
        assert_mirrored(&listener.handle_event(hook("PreInvocation")).await);
        listener.finish_mirrors().await;
        let ctx = remote(&mcp).bound("antigravity", SID).await.expect("bound").context_id;
        let author = PrincipalId::for_agent_session(SID);
        let imported = || async {
            blocks(&mcp, ctx).await.into_iter().filter(|b| b.author() == author)
                .map(|b| (b.kind, b.role, b.content)).collect::<Vec<_>>()
        };
        let first = imported().await;
        let kinds: Vec<_> = first.iter().map(|(kind, role, _)| (*kind, *role)).collect();
        assert_eq!(kinds, [
            (BlockKind::Text, Role::User), (BlockKind::Thinking, Role::Model), (BlockKind::Text, Role::Model),
            (BlockKind::ToolCall, Role::Tool), (BlockKind::ToolResult, Role::Tool), (BlockKind::Text, Role::Model),
        ]);
        assert_eq!(first[4].2, long, "a result is mirrored whole");

        // A wake-up repeats lastUserInput. A listener that has read nothing
        // yet (a restarted bridge) reads the whole log again.
        rows.push(serde_json::json!({"step_index": 4, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "content": wake}));
        write(&rows);
        let restarted = listener_for(&mcp);
        assert_mirrored(&restarted.handle_event(hook("Stop")).await);
        restarted.finish_mirrors().await;
        let after = imported().await;
        assert_eq!(after[..first.len()], first[..], "nothing is written twice");
        assert_eq!(after[first.len()..], [(BlockKind::Text, Role::System, "task done".to_string())]);
    });
}

/// Rows no hook announced are read before the session is archived, and before
/// the process exits.
#[test]
fn an_antigravity_log_is_read_once_more_at_shutdown_and_at_session_end() {
    run_local(async {
        let server = start_server().await;
        let mcp = connect_mcp(&server, None);
        let listener = listener_for(&mcp);
        wait_connected(&mcp).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript_full.jsonl");
        let user = |step: u64, text: &str| serde_json::json!({"step_index": step, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": text});
        let write = |rows: &[serde_json::Value]| {
            std::fs::write(&path, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        };
        let hook = |name: &str| {
            kaijutsu_mcp::hook_adapter::HookSource::Antigravity
                .adapt(serde_json::json!({"conversationId": SID, "hookEventName": name, "reason": "clear", "transcriptPath": path}))
                .expect("an Antigravity event")
        };
        let mut rows = vec![user(0, "one")];
        write(&rows);
        assert_mirrored(&listener.handle_event(hook("Stop")).await);
        listener.finish_mirrors().await;
        let ctx = remote(&mcp).bound("antigravity", SID).await.expect("bound").context_id;
        let author = PrincipalId::for_agent_session(SID);
        let texts = || async { mirrored(&mcp, ctx, author).await.into_iter().map(|(_, text)| text).collect::<Vec<_>>() };

        rows.push(user(1, "at shutdown"));
        write(&rows);
        listener.finish_mirrors().await;
        assert_eq!(texts().await, ["one", "at shutdown"]);

        rows.push(user(2, "at session end"));
        write(&rows);
        assert_mirrored(&listener.handle_event(hook("SessionEnd")).await);
        assert!(texts().await.contains(&"at session end".to_string()), "{:?}", texts().await);
        assert!(is_archived(&mcp, ctx).await);
    });
}
