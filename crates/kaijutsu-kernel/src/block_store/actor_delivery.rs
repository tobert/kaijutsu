//! Atomic insertion of an addressed actor message as an ordinary drift block.
//!
//! The message receipt and the drift cursor commit in the same transaction as
//! the journal op and block rows; publication happens only after commit.

use super::*;
use crate::kernel_db::actor_instance::{ActorDelivery, ActorLetter};

impl BlockStore {
    /// Atomically commit a dormant actor wake alongside every queued inbox
    /// assignment in one SQLite transaction.
    ///
    /// Each queued letter receives its own monotonic oplog sequence number
    /// (`base_seq + idx`), so multiple letters from distinct actors sharing the
    /// same performer never collide on `drift_deliveries(context_id, sender,
    /// delivery_seq)` and subsequent ordinary drifts strictly follow them.
    ///
    /// `commit` runs outside the transaction (e.g. `KernelDb::resume_actor_into`)
    /// and invokes its callback inside the single database transaction right
    /// after `next` has its `contexts`/`documents`/`actor_memberships` rows.
    /// On error, the unowned `next` document is marked poisoned so the caller
    /// discards it; nothing is published until after commit.
    pub(crate) fn commit_actor_wake<T>(
        &self,
        next: ContextId,
        letters: &[(ActorLetter, Option<String>)],
        commit: impl FnOnce(
            &KernelDb,
            Box<dyn FnOnce(&KernelDb) -> crate::kernel_db::KernelDbResult<()> + '_>,
        ) -> crate::kernel_db::KernelDbResult<T>,
        after_ops: impl FnOnce(&KernelDb, &[(BlockId, u64)]) -> crate::kernel_db::KernelDbResult<()>,
    ) -> BlockStoreResult<T> {
        let db_handle = self.journaling_db()?.ok_or(BlockStoreError::NoDatabaseConfigured)?;
        let mut entry = self
            .get_mut(next)
            .ok_or(BlockStoreError::DocumentNotFound(next))?;
        let before = entry.doc.version();
        let before_agent = *entry.last_agent.read();
        let base_seq = entry.next_accepted_seq();
        let mut prepared: Vec<(u64, SyncPayload, Vec<u8>)> = Vec::with_capacity(letters.len());
        let mut receipts: Vec<(BlockId, u64)> = Vec::with_capacity(letters.len());
        let mut events: Vec<BlockFlow> = Vec::with_capacity(letters.len());
        if !letters.is_empty() {
            entry.poisoned = true;
        }
        for (idx, (letter, source_model)) in letters.iter().enumerate() {
            let after = entry.doc.block_ids_ordered().last().copied();
            let (payload, mut block_events, (block_id, _)) = match self.prepare_drift_insert(
                &mut entry,
                next,
                None,
                after.as_ref(),
                letter.content.clone(),
                letter.source,
                source_model.clone(),
                kaijutsu_types::DriftKind::Push,
                Some(letter.performer),
                false,
            ) {
                Ok(built) => built,
                Err(error) => {
                    entry.poisoned = entry.doc.version() != before;
                    if entry.poisoned {
                        self.live_status.remove(&next);
                    }
                    return Err(error);
                }
            };
            let payload_bytes = codec::encode(&payload)
                .map_err(|e| BlockStoreError::Serialization(e.to_string()))?;
            let seq = base_seq + idx as u64;
            prepared.push((seq, payload, payload_bytes));
            receipts.push((block_id, seq));
            events.append(&mut block_events);
        }
        let doc_version = entry.version();
        let write_rows = entry.kind != DocKind::File && self.block_rows_wanted();
        let doc_ref = &entry.doc;
        let prepared_ref = &prepared;
        let receipts_ref = &receipts;
        let db_guard = db_handle.lock();
        let outcome = commit(
            &db_guard,
            Box::new(move |db| {
                for (seq, payload, payload_bytes) in prepared_ref {
                    db.append_op(next, *seq as i64, payload_bytes)?;
                    if write_rows {
                        db.apply_block_rows(next, payload, doc_ref, doc_version)?;
                    }
                }
                after_ops(db, receipts_ref)
            }),
        );
        let value = match outcome {
            Ok(value) => value,
            Err(error) => {
                if !prepared.is_empty() {
                    self.restore_entry_on_failure(next, &mut entry, before_agent, Some(&db_guard));
                }
                return Err(BlockStoreError::Db(error.to_string()));
            }
        };
        if let Some((last_seq, _, _)) = prepared.last() {
            let added_bytes: u64 = prepared.iter().map(|(_, _, b)| b.len() as u64).sum();
            entry.next_journal_seq.store(*last_seq, Ordering::SeqCst);
            entry
                .uncompacted_count
                .fetch_add(prepared.len() as u64, Ordering::SeqCst);
            entry
                .uncompacted_bytes
                .fetch_add(added_bytes, Ordering::SeqCst);
            drop(db_guard);
            self.recompute_live_status(next, &entry.doc.statuses_ordered());
            self.emit_group(anchor_inserts(&entry.doc, events));
            entry.poisoned = false;
        }
        Ok(value)
    }

    /// Insert an addressed actor message as a normal `DriftKind::Push` block.
    ///
    /// Returns `Some(block_id)` for a newly accepted delivery and `None` when
    /// the delivery was already recorded. A delivery whose recorded receipt
    /// disagrees with this message is an error. Requires the persistent journal.
    pub(crate) fn insert_authorized_actor_drift(
        &self,
        delivery: &ActorDelivery,
        source_model: Option<String>,
        authorize: impl Fn(&KernelDb) -> crate::kernel_db::KernelDbResult<()>,
    ) -> BlockStoreResult<Option<BlockId>> {
        let db_handle = self.journaling_db()?.ok_or(BlockStoreError::NoDatabaseConfigured)?;
        let context_id = delivery.target_context;
        let mut entry = self.get_mut(context_id)
            .ok_or(BlockStoreError::DocumentNotFound(context_id))?;
        let db_guard = db_handle.lock();
        if db_guard
            .check_actor_delivery(delivery)
            .map_err(|e| BlockStoreError::Db(e.to_string()))?
            .is_some()
        {
            return Ok(None);
        }
        authorize(&db_guard).map_err(|e| BlockStoreError::Db(e.to_string()))?;
        self.accept_locked_recorded(context_id, &mut entry, Some(db_guard), |entry| {
            let after = entry.doc.block_ids_ordered().last().copied();
            self.prepare_drift_insert(
                entry,
                context_id,
                None,
                after.as_ref(),
                delivery.content.clone(),
                delivery.source_context,
                source_model,
                kaijutsu_types::DriftKind::Push,
                Some(delivery.performer),
                false,
            )
        }, |db, &(block, delivery_seq)| {
            authorize(db)?;
            db.record_actor_delivery(delivery, block)?;
            db.record_drift_delivery(block, delivery_seq)?;
            Ok(())
        }).map(|(block, _)| Some(block))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flows::FlowBus;
    use crate::kernel_db::{CharacterRow, ContextRow};
    use kaijutsu_types::{ContextState, DriftKind};

    impl BlockStore {
        fn insert_actor_drift(&self, delivery: &ActorDelivery, model: Option<String>) -> BlockStoreResult<Option<BlockId>> {
            self.insert_authorized_actor_drift(delivery, model, |_| Ok(()))
        }
    }

    struct ActorRig {
        db: DbHandle,
        ws: WorkspaceId,
        store: BlockStore,
        bus: SharedBlockFlowBus,
        source: ContextId,
        target: ContextId,
        performer: PrincipalId,
        _dir: tempfile::TempDir,
    }

    fn create_actor_context(
        db: &DbHandle,
        ws: WorkspaceId,
        creator: PrincipalId,
        performer: PrincipalId,
        console: ContextId,
    ) -> ContextId {
        let context_id = ContextId::new();
        let guard = db.lock();
        guard.insert_context_with_document(&ContextRow {
            context_id,
            label: Some(format!("actor-{}", context_id.short())),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: creator,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            concluded_at: None,
            workspace_id: Some(ws),
            preset_id: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None,
            supervisor_ctx: None,
            persona: None,
            board_id: None,
        }, ws).unwrap();
        guard.update_performer(context_id, Some(performer)).unwrap();
        guard.set_context_supervisor(context_id, Some(console)).unwrap();
        guard.in_transaction(|tx| tx.start_actor_instance(context_id)).unwrap();
        context_id
    }

    fn actor_rig() -> ActorRig {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(parking_lot::Mutex::new(
            KernelDb::open(dir.path().join("kernel.db")).unwrap(),
        ));
        let creator = PrincipalId::system();
        let (root, console) = db.lock().seed_test_root_console().unwrap();
        let ws = db.lock().get_or_create_default_workspace(root).unwrap();
        let performer = PrincipalId::new();
        db.lock().insert_character(&CharacterRow {
            rc_dir: Some("coder".into()),
            console_ctx: None,
            mcp_hub_ctx: None,
            principal_id: performer,
            name: format!("worker-{}", performer.short()),
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root: false,
        }).unwrap();
        let source = create_actor_context(&db, ws, creator, performer, console);
        let target = create_actor_context(&db, ws, creator, performer, console);
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(64));
        let store = BlockStore::with_db_and_flows(db.clone(), ws, creator, bus.clone());
        store.load_from_db().unwrap();
        ActorRig { db, ws, store, bus, source, target, performer, _dir: dir }
    }

    impl ActorRig {
        fn delivery(&self, content: &str) -> ActorDelivery {
            use crate::mcp::{Capability, ContextToolBinding};
            let mut db = self.db.lock();
            let mut binding = ContextToolBinding::new();
            binding.grant(Capability::Drift);
            db.upsert_context_binding(self.source, &binding).unwrap();
            let epoch = db.begin_continuation(self.source, 1).unwrap().epoch;
            let turn = kaijutsu_types::TurnId::new();
            db.begin_turn(&crate::TurnStart {
                turn_id: turn, context_id: self.source, performer: self.performer,
                role: crate::model_resolution::MODEL.into(), provider: "mock".into(), model: "fixture".into(), started_at: 1,
            }).unwrap();
            let mut inv = crate::invocation::Invocation::new(self.performer, Some(self.source), kaijutsu_types::SessionId::new());
            inv.bind_turn(turn, Some(epoch));
            db.reserve_actor_assignment(&inv, self.target, content).unwrap()
        }

        fn count(&self, table: &str) -> i64 {
            self.db.lock().conn_for_ledger()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))
                .unwrap()
        }

        fn count_for_document(&self, table: &str, context: ContextId) -> i64 {
            self.db.lock().conn_for_ledger()
                .query_row(&format!("SELECT count(*) FROM {table} WHERE document_id = ?1"),
                    rusqlite::params![context.as_bytes().as_slice()], |row| row.get(0))
                .unwrap()
        }

        fn exec(&self, sql: &str) {
            self.db.lock().conn_for_ledger().execute_batch(sql).unwrap();
        }
    }

    #[test]
    fn actor_drift_accepts_once_and_dedupes_without_an_event() {
        let rig = actor_rig();
        let mut sub = rig.bus.subscribe("block.>");
        let delivery = rig.delivery("addressed payload");

        let block = rig.store.insert_actor_drift(&delivery, Some("fixture-model".into()))
            .unwrap().expect("first delivery is accepted");
        let msg = sub.try_recv().expect("the accepted insert is published");
        match msg.payload {
            BlockFlow::Inserted { block: inserted, .. } => assert_eq!(inserted.id, block),
            other => panic!("expected an insert event, got {other:?}"),
        }

        let blocks = rig.store.block_snapshots(rig.target).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, BlockKind::Drift);
        assert_eq!(blocks[0].drift_kind, Some(DriftKind::Push));
        assert_eq!(blocks[0].source_context, Some(rig.source));
        assert_eq!(blocks[0].content, delivery.content);
        assert!(blocks[0].content.ends_with("addressed payload"));
        assert_eq!(blocks[0].id.principal_id, rig.performer);
        assert_eq!(blocks[0].source_model.as_deref(), Some("fixture-model"));

        let cursor = rig.db.lock().drift_deliveries_after(rig.target, rig.performer, 0).unwrap();
        assert_eq!(cursor.len(), 1);
        assert_eq!(cursor[0].1, block);
        assert_eq!(rig.db.lock().check_actor_delivery(&delivery).unwrap(), Some(block));

        assert_eq!(rig.store.insert_actor_drift(&delivery, None).unwrap(), None,
            "the recorded message is already delivered");
        assert!(sub.try_recv().is_none(), "dedupe publishes no event");
        assert_eq!(rig.store.block_snapshots(rig.target).unwrap().len(), 1);
        assert_eq!(rig.count_for_document("blocks", rig.target), 1);
        assert_eq!(rig.count_for_document("oplog", rig.target), 1);
        assert_eq!(rig.count("drift_deliveries"), 1);
    }

    #[test]
    fn a_revocation_before_delivery_blocks_without_poisoning_the_document() {
        let rig = actor_rig();
        let delivery = rig.delivery("requires drift");
        rig.db.lock().upsert_context_binding(rig.source, &crate::mcp::ContextToolBinding::new()).unwrap();
        assert!(rig.store.insert_actor_drift(&delivery, None).is_err(), "never borrow a grant from an assignment");
        assert!(rig.store.block_snapshots(rig.target).unwrap().is_empty());
        assert_eq!(rig.count("drift_deliveries"), 0);
        assert_eq!(rig.count("actor_messages"), 1, "retain the undelivered message");
    }

    #[test]
    fn a_changed_membership_during_acceptance_rolls_back_the_block_and_receipt() {
        let rig = actor_rig();
        let mut sub = rig.bus.subscribe("block.>");
        let delivery = rig.delivery("binding changed");
        rig.exec("CREATE TRIGGER retire_recipient AFTER INSERT ON blocks
             BEGIN UPDATE actor_memberships SET current = 0 WHERE context_id = NEW.document_id; END;");
        assert!(rig.store.insert_actor_drift(&delivery, None).is_err());
        assert!(sub.try_recv().is_none());
        assert_eq!(rig.count_for_document("blocks", rig.target), 0);
        assert_eq!(rig.count_for_document("oplog", rig.target), 0);
        assert_eq!(rig.count("drift_deliveries"), 0);
        assert!(rig.db.lock().actor_instance(rig.target).unwrap().is_some());
        assert!(rig.db.lock().check_actor_delivery(&delivery).unwrap().is_none());
    }

    #[test]
    fn actor_drift_rolls_back_receipt_and_block_when_cursor_write_fails() {
        let rig = actor_rig();
        let mut sub = rig.bus.subscribe("block.>");
        let delivery = rig.delivery("rolled back");
        rig.exec(
            "CREATE TRIGGER fail_drift_cursor BEFORE INSERT ON drift_deliveries \
             BEGIN SELECT RAISE(ABORT, 'injected cursor failure'); END;",
        );

        let error = rig.store.insert_actor_drift(&delivery, None).unwrap_err();
        assert!(error.to_string().contains("injected cursor failure"), "{error}");
        assert!(sub.try_recv().is_none(), "a rolled back insert publishes nothing");
        assert_eq!(rig.count_for_document("blocks", rig.target), 0);
        assert_eq!(rig.count_for_document("oplog", rig.target), 0);
        assert_eq!(rig.count("drift_deliveries"), 0);
        assert!(!rig.store.documents.get(&rig.target).unwrap().poisoned,
            "the document rolls back cleanly without poisoning");
        assert!(rig.store.block_snapshots(rig.target).unwrap().is_empty(),
            "in-memory state matches rolled-back rows");
        assert_eq!(rig.db.lock().check_actor_delivery(&delivery).unwrap(), None,
            "the actor receipt rolls back with the block");
        rig.exec("DROP TRIGGER fail_drift_cursor;");

        let reopened = BlockStore::with_db_and_flows(
            rig.db.clone(), rig.ws, PrincipalId::system(), rig.bus.clone(),
        );
        reopened.load_from_db().unwrap();
        assert!(reopened.block_snapshots(rig.target).unwrap().is_empty());
        let retried = reopened.insert_actor_drift(&delivery, None).unwrap()
            .expect("a clean retry accepts the delivery");
        assert_eq!(reopened.block_snapshots(rig.target).unwrap().len(), 1);
        assert_eq!(reopened.block_snapshots(rig.target).unwrap()[0].id, retried);
    }

    #[test]
    fn actor_drift_rolls_back_when_block_rows_fail() {
        let rig = actor_rig();
        let mut sub = rig.bus.subscribe("block.>");
        let delivery = rig.delivery("block write fails");
        rig.exec(
            "CREATE TRIGGER fail_actor_blocks BEFORE INSERT ON blocks \
             BEGIN SELECT RAISE(ABORT, 'injected block failure'); END;",
        );

        let error = rig.store.insert_actor_drift(&delivery, None).unwrap_err();
        assert!(error.to_string().contains("injected block failure"), "{error}");
        assert!(sub.try_recv().is_none(), "failed row write publishes nothing");
        assert_eq!(rig.count_for_document("blocks", rig.target), 0);
        assert_eq!(rig.count_for_document("oplog", rig.target), 0);
        assert_eq!(rig.count("drift_deliveries"), 0);
        assert_eq!(rig.db.lock().check_actor_delivery(&delivery).unwrap(), None);
        assert!(!rig.store.documents.get(&rig.target).unwrap().poisoned);
        assert!(rig.store.block_snapshots(rig.target).unwrap().is_empty());
    }
}
