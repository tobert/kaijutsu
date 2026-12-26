//! Advisory context-fill reminders for eligible actor contexts.
//!
//! `emit` runs after hydration. Crossing a threshold must both append the
//! reminder to the already-hydrated outgoing request and persist it as a
//! kernel instruction notification, once per threshold per context.

use super::*;

const BANDS: [(u8, &str); 4] = [
    (25, "25%: check the queue and boards."),
    (50, "50%: consolidate findings."),
    (75, "75%: reconcile receipts and prepare a handoff."),
    (90, "90%: consider rotation before starting substantial new work."),
];

pub(super) fn emit(
    documents: &SharedBlockStore, context: ContextId, messages: &[LlmMessage], window: Option<u64>,
) -> crate::BlockStoreResult<bool> {
    let Some(window) = window.filter(|&n| n != 0) else { return Ok(false) };
    let used = crate::estimate_tokens(messages).saturating_mul(100) / window;
    let Some(&(band, _)) = BANDS.iter().rev().find(|(n, _)| used >= u64::from(*n)) else { return Ok(false) };
    documents.insert_actor_reminder(context, band, |previous| {
        let advice = BANDS.iter().filter(|(n, _)| *n > previous && *n <= band)
            .map(|(_, text)| *text).collect::<Vec<_>>().join(" ");
        format!("Context fill: about {used}% of {window} tokens. {advice}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use parking_lot::Mutex;
    use crate::{BlockStore, DbHandle};
    use crate::kernel_db::{CharacterRow, ContextRow};
    use kaijutsu_types::ContextState;

    fn actor_context(db: KernelDb) -> (DbHandle, ContextId) {
        let db = Arc::new(Mutex::new(db));
        let context = ContextId::new();
        {
            let guard = db.lock();
            let (_, console) = guard.seed_test_root_console().unwrap();
            let ws = guard.get_or_create_default_workspace(PrincipalId::system()).unwrap();
            let performer = PrincipalId::new();
            guard.insert_character(&CharacterRow {
                rc_dir: Some("worker".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: performer, name: format!("worker-{}", performer.short()),
                created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            guard.insert_context_with_document(&ContextRow {
                context_id: context, label: Some("actor".into()), system_prompt: None,
                context_state: ContextState::Live, created_at: 1_000, created_by: PrincipalId::system(),
                forked_from: None, fork_kind: None, archived_at: None, concluded_at: None,
                workspace_id: Some(ws), preset_id: None, last_activity_at: None,
                promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None, origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            }, ws).unwrap();
            guard.update_performer(context, Some(performer)).unwrap();
            guard.set_context_supervisor(context, Some(console)).unwrap();
            guard.in_transaction(|tx| tx.start_actor_instance(context)).unwrap();
            assert!(guard.actor_instance(context).unwrap().is_some());
        }
        (db, context)
    }

    fn store_for(db: &DbHandle, context: ContextId) -> SharedBlockStore {
        let ws = db.lock().get_context(context).unwrap().unwrap().workspace_id.unwrap();
        let store = Arc::new(BlockStore::with_db(db.clone(), ws, PrincipalId::system()));
        assert!(store.load_one_from_db(context).unwrap());
        store
    }

    fn text(message: &LlmMessage) -> String {
        match &message.content {
            crate::llm::MessageContent::Text(text) => text.clone(),
            _ => panic!("reminder must be a text system message"),
        }
    }

    fn notices(store: &SharedBlockStore, context: ContextId) -> Vec<kaijutsu_types::BlockSnapshot> {
        store.block_snapshots(context).unwrap().into_iter()
            .filter(|block| block.kind == BlockKind::Notification).collect()
    }

    fn user(bytes: usize) -> Vec<LlmMessage> {
        vec![LlmMessage::user("x".repeat(bytes))]
    }

    fn deliver(store: &SharedBlockStore, context: ContextId, messages: &mut Vec<LlmMessage>, window: Option<u64>) {
        let point = store.last_block_id(context).unwrap_or_else(|| {
            store.insert_block(context, None, None, Role::User, BlockKind::Text, "ready", Status::Done, ContentType::Plain).unwrap()
        });
        if super::emit(store, context, messages, window).unwrap() {
            let tail = crate::ConversationMailbox::new().live_tail(&store.block_snapshots(context).unwrap(), &point).unwrap();
            assert_eq!(tail.delivered.len(), 1);
            messages.extend(tail.messages);
        }
    }

    #[test]
    fn crossing_threshold_updates_outgoing_messages_and_persists_notice() {
        let dir = tempfile::tempdir().unwrap();
        let (db, context) = actor_context(KernelDb::open(dir.path().join("kernel.db")).unwrap());
        let store = store_for(&db, context);

        // 1200 bytes -> ~304 tokens against 1000: 30.4%, crossing 25%.
        let mut messages = user(1200);
        deliver(&store, context, &mut messages, Some(1000));
        assert_eq!(messages.len(), 2, "hydration already ran; outgoing request gains the reminder now");
        assert_eq!(messages.last().unwrap().role, crate::llm::Role::System);
        let notice = text(messages.last().unwrap());
        assert!(notice.contains("25%"), "notice names the crossed band: {notice}");
        let blocks = notices(&store, context);
        assert_eq!(blocks.len(), 1, "notification block persists for later turns");
        assert_eq!((blocks[0].role, blocks[0].kind), (Role::System, BlockKind::Notification));
        assert_eq!(blocks[0].id.principal_id, PrincipalId::system());
        assert!(blocks[0].notification.is_none(), "kernel instruction, not a broker payload");
        assert_eq!(blocks[0].content, notice);

        deliver(&store, context, &mut messages, Some(1000));
        assert_eq!(messages.len(), 2, "same threshold does not repeat");
        assert_eq!(notices(&store, context).len(), 1);

        // 3200 bytes -> ~804 tokens: 80.4%, skipping 50% and 75%.
        let mut jumped = user(3200);
        deliver(&store, context, &mut jumped, Some(1000));
        assert_eq!(jumped.len(), 2, "skipped bands coalesce into one notice");
        let combined = text(jumped.last().unwrap());
        assert!(combined.contains("50%") && combined.contains("75%"), "{combined}");
        assert_eq!(notices(&store, context).len(), 2);
        deliver(&store, context, &mut jumped, Some(1000));
        assert_eq!((jumped.len(), notices(&store, context).len()), (2, 2));

        // 3800 bytes -> ~954 tokens: 95.4%, crossing 90%.
        let mut near = user(3800);
        deliver(&store, context, &mut near, Some(1000));
        assert_eq!(near.len(), 2);
        assert!(text(near.last().unwrap()).contains("90%"));
        assert_eq!(notices(&store, context).len(), 3);
    }

    #[test]
    fn watermark_survives_reopen_and_unknown_windows_do_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let context = {
            let (db, context) = actor_context(KernelDb::open(&path).unwrap());
            let store = store_for(&db, context);

            let mut small = user(800); // ~204 tokens: 20.4%
            deliver(&store, context, &mut small, Some(1000));
            assert_eq!((small.len(), notices(&store, context).len()), (1, 0), "below 25% does nothing");

            let mut messages = user(1200);
            deliver(&store, context, &mut messages, Some(1000));
            assert_eq!((messages.len(), notices(&store, context).len()), (2, 1));
            context
        };

        let db = Arc::new(Mutex::new(KernelDb::open(&path).unwrap()));
        let store = store_for(&db, context);
        assert_eq!(notices(&store, context).len(), 1, "persisted notice reloads");
        let mut same = user(1200);
        deliver(&store, context, &mut same, Some(1000));
        assert_eq!((same.len(), notices(&store, context).len()), (1, 1), "persisted high-water suppresses repeat");

        let mut next = user(2400); // ~604 tokens: 60.4%, crossing 50%.
        deliver(&store, context, &mut next, Some(1000));
        assert_eq!((next.len(), notices(&store, context).len()), (2, 2));
        assert!(text(next.last().unwrap()).contains("50%"));

        for window in [None, Some(0)] {
            let mut ignored = user(4000);
            deliver(&store, context, &mut ignored, window);
            assert_eq!((ignored.len(), notices(&store, context).len()), (1, 2), "unknown window never guesses or records");
        }
    }
}
