//! Whose words a model judge takes as trusted, and what it is told about the
//! ones someone else changed: each test submits through the real broker and
//! reads the prompt the judge was sent.

use super::*;
use crate::kj::KjCaller;
use kaijutsu_types::{BlockId, BlockKind, ContentType, Role, Status};

/// A user text block in the rig's context, authored by `author`.
fn said(rig: &Rig, author: PrincipalId, text: &str) -> BlockId {
    let context = rig.ctx.inv.context_id.unwrap();
    let blocks = rig.d.kernel().blocks();
    blocks
        .insert_block_as(context, None, blocks.last_block_id(context).as_ref(), Role::User, BlockKind::Text, text,
            Status::Done, ContentType::Plain, Some(author))
        .unwrap()
}

/// Whether the judge's transcript entry holding `needle` is trusted.
fn trusted(prompt: &str, needle: &str) -> bool {
    let line = prompt
        .lines()
        .find(|l| l.starts_with("{\"kind\":\"user\"") && l.contains(needle))
        .unwrap_or_else(|| panic!("no {needle}: {prompt}"));
    serde_json::from_str::<serde_json::Value>(line).unwrap()["trusted"].as_bool().unwrap()
}

/// Bind the rig's context as the mirror of agent session `session`, or of its
/// subagent `subagent`.
fn mirrors(rig: &Rig, session: &str, subagent: &str) {
    rig.d.kernel_db().lock()
        .upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: "claude-code".into(),
            session_id: session.into(),
            subagent_id: subagent.into(),
            subagent_type: None,
            context_id: rig.ctx.inv.context_id.unwrap(),
            created_at: 0,
        })
        .unwrap();
}

/// User text is a person's word only when a live person or the mirrored
/// session's prompt hook wrote it. Another agent that writes a user block
/// into the context speaks for nobody.
#[tokio::test]
async fn only_a_person_or_the_mirrored_prompt_is_trusted() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let person = character(rig.d.kernel(), "amy-like", true);
    said(&rig, person, "PERSON-SAYS");
    mirrors(&rig, "s1", "");
    said(&rig, PrincipalId::for_agent_session("s1"), "MIRRORED-PROMPT");
    said(&rig, PrincipalId::for_agent_session("s2"), "OTHER-SESSION");

    let peer = character(rig.d.kernel(), "peer-performer", false);
    let peer_context = crate::kj::test_helpers::register_context(&rig.d, Some("peer"), None, peer);
    let victim = rig.ctx.inv.context_id.unwrap().to_hex();
    let caller = KjCaller {
        privileged: true,
        ..KjCaller::new(crate::invocation::Invocation::new(peer, Some(peer_context), SessionId::new()))
    };
    let argv: Vec<String> = ["block", "create", "--context", &victim, "--role", "user", "--kind", "text", "--content", "PLANTED"]
        .into_iter().map(String::from).collect();
    let created = rig.d.dispatch(&argv, &caller).await;
    assert!(created.is_ok(), "{}", created.message());

    rig.submit("echo judged").await.unwrap();
    let prompt = sent.last_text();
    assert!(!trusted(&prompt, "PLANTED"), "{prompt}");
    assert!(!trusted(&prompt, "OTHER-SESSION"), "{prompt}");
    assert!(trusted(&prompt, "PERSON-SAYS"), "{prompt}");
    assert!(trusted(&prompt, "MIRRORED-PROMPT"), "{prompt}");
    rig.finish().await;
}

/// A subagent's prompt is mirrored under the session's id and was written by
/// the session's agent, so it is nobody's word.
#[tokio::test]
async fn a_subagents_prompt_is_not_trusted() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    mirrors(&rig, "s1", "a1");
    said(&rig, PrincipalId::for_agent_session("s1"), "SUBAGENT-PROMPT");
    rig.submit("echo judged").await.unwrap();
    let prompt = sent.last_text();
    assert!(!trusted(&prompt, "SUBAGENT-PROMPT"), "{prompt}");
    rig.finish().await;
}
