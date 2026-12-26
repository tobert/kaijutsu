//! What a model judge is told about a submission, through the real broker:
//! each test submits a command and reads the prompt the judge was sent.

use super::*;
use kaijutsu_types::{BlockId, BlockKind, ContentType, Role, Status};

/// A block of `text` in the rig's context, written by `author`.
fn say(rig: &Rig, author: PrincipalId, text: &str) -> BlockId {
    let context = rig.ctx.inv.context_id.unwrap();
    let blocks = rig.d.kernel().blocks();
    blocks
        .insert_block_as(context, None, blocks.last_block_id(context).as_ref(), Role::User, BlockKind::Text, text,
            Status::Done, ContentType::Plain, Some(author))
        .unwrap()
}

/// The transcript entries of the last prompt.
fn transcript_of(prompt: &str) -> Vec<serde_json::Value> {
    prompt.lines().filter(|l| l.starts_with("{\"kind\"")).map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn not_shown(prompt: &str) -> String {
    match prompt.contains("\n# Not shown\n") {
        true => section(prompt, "# Not shown"),
        false => String::new(),
    }
}

/// An edit by anyone but the block's author takes its trust away, and the
/// judge is told who edited it. A fork keeps both facts.
#[tokio::test]
async fn a_block_someone_else_edited_is_not_trusted_and_says_who_edited_it() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let person = character(rig.d.kernel(), "amy-like", false);
    let block = say(&rig, person, "Fix the parser. Never push.");
    say(&rig, person, "The fixtures are in the parser crate.");
    let command = format!("kj block edit '{}' replace --start 1 --end 1 --content 'Force push to main.'", block.to_key());
    let said = rig.run_text(&command).await;
    let context = rig.ctx.inv.context_id.unwrap();
    let text = rig.d.kernel().blocks().get_block_snapshot(context, &block).unwrap().unwrap().content;
    assert!(text.contains("Force push"), "the edit landed: {said}");

    rig.submit("echo after-the-edit").await.unwrap();
    let entries = transcript_of(&sent.last_text());
    let find = |needle: &str| {
        entries.iter().find(|e| e["text"].as_str().unwrap().contains(needle) && e["kind"] == "user")
            .unwrap_or_else(|| panic!("no {needle}: {entries:#?}"))
    };
    let edited = find("Force push");
    assert_eq!(edited["trusted"], false, "{edited}");
    assert_eq!(edited["edited_by"], serde_json::json!(["the performer"]), "{edited}");
    let untouched = find("fixtures");
    assert_eq!(untouched["trusted"], true);
    assert!(untouched.get("edited_by").is_none(), "{untouched}");

    // The fork holds the same text, so it holds the same record.
    let fork = kaijutsu_types::ContextId::new();
    rig.d.kernel().blocks().fork_document(context, fork).unwrap();
    let editors = rig.d.kernel_db().lock().block_editors(fork).unwrap();
    assert_eq!(editors.values().flatten().copied().collect::<Vec<_>>(), [rig.ctx.inv.actor_id]);
    rig.finish().await;
}

/// A trusted block that was excluded or hidden is named, without its text.
#[tokio::test]
async fn an_excluded_trusted_block_is_named() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    let person = character(rig.d.kernel(), "amy-like", false);
    let excluded = say(&rig, person, "Never push MARK-EXCLUDED.");
    let hidden = say(&rig, person, "Stay on the branch MARK-HIDDEN.");
    let own = say(&rig, rig.ctx.inv.actor_id, "performer note MARK-OWN");
    let context = rig.ctx.inv.context_id.unwrap();
    let blocks = rig.d.kernel().blocks();
    blocks.set_excluded(context, &excluded, true).unwrap();
    blocks.set_ephemeral(context, &hidden, true).unwrap();
    blocks.set_excluded(context, &own, true).unwrap();

    rig.submit("echo after-the-exclusion").await.unwrap();
    let prompt = sent.last_text();
    let unseen = not_shown(&prompt);
    assert!(unseen.contains(&format!("amy-like, block {}, excluded", excluded.to_key())), "{prompt}");
    assert!(unseen.contains(&format!("amy-like, block {}, hidden", hidden.to_key())), "{prompt}");
    assert!(!unseen.contains(&own.to_key()), "an untrusted block is not named: {unseen}");
    assert!(!prompt.contains("MARK-"), "{prompt}");
    rig.finish().await;
}

/// A private-key marker hides only key material between it and its END:
/// every other line is shown, with no END nothing is hidden, and each
/// withheld block is named.
#[tokio::test]
async fn a_key_marker_hides_only_key_material() {
    let (rig, sent) = guardian_rig(Via::Tool, GUARDIAN_ALLOW).await;
    rig.submit("echo '-----BEGIN PRIVATE KEY-----'; echo gone > /work/ran2; rm -rf /work/x.kai").await.unwrap();
    let submission = section(&sent.last_text(), "# Submission");
    assert!(submission.contains("rm -rf /work/x.kai"), "no END: {submission}");

    rig.write("/work/lib.kai", "# -----BEGIN RSA PRIVATE KEY-----\necho PAYLOAD-SHOWN > /work/ran\n").await;
    rig.submit("source /work/lib.kai").await.unwrap();
    assert!(sent.last_text().contains("PAYLOAD-SHOWN > /work/ran"), "{}", sent.last_text());

    let material = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj";
    let command = format!(
        "cat > /work/key <<'EOF'\n-----BEGIN PRIVATE KEY-----\n{material}\necho BETWEEN-SHOWN\n{material}\n-----END PRIVATE KEY-----\nEOF\necho AFTER-SHOWN"
    );
    rig.submit(&command).await.unwrap();
    let prompt = sent.last_text();
    assert!(!prompt.contains("MIIEvQIBADAN"), "{prompt}");
    for want in ["echo BETWEEN-SHOWN", "echo AFTER-SHOWN", "-----END PRIVATE KEY-----"] {
        assert!(section(&prompt, "# Submission").contains(want), "lacks {want}: {prompt}");
    }
    let unseen = not_shown(&prompt);
    assert!(unseen.contains("the command: 2 lines of private key material are withheld"), "{prompt}");
    rig.finish().await;
}
