use super::*;
use crate::{KjCaller, KjDispatcher, KjResult, TurnStart, invocation::Invocation};
use crate::kernel_db::{KernelDb, actor_instance::ActorDelivery};
use crate::kj::test_helpers::{argv, perform_with_rc_dir, register_context_with_model, register_root_context, test_dispatcher_persistent};
use crate::mcp::{Capability, ContextToolBinding, InstancePolicy, servers::ShellServer};
use crate::runtime::turn_request::{TurnAdmission, TurnRequest};
use crate::vfs::VfsOps;
use kaijutsu_types::{BlockId, SessionId};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

struct Rig {
    dispatcher: Arc<KjDispatcher>,
    lead: ContextId,
    player: PrincipalId,
    seed: BlockId,
    cursor: String,
}

impl Rig {
    async fn new() -> Self {
        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        let kernel = dispatcher.kernel();
        let broker = kernel.broker();
        broker.set_kj_dispatcher(&dispatcher).await;
        broker.set_db(kernel.kernel_db().clone()).await;
        broker.register(Arc::new(ShellServer::new(Arc::downgrade(broker))), InstancePolicy::for_shell(kernel)).await.unwrap();
        kernel.vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"), b"[global]\nuncovered = 'allow'\n").await.unwrap();
        let player = PrincipalId::new();
        let root = register_root_context(&dispatcher);
        let lead = register_context_with_model(&dispatcher, Some("lead"), Some(root), player, &[crate::model_resolution::MODEL]);
        perform_with_rc_dir(&dispatcher, lead, "reply-wake-test");
        kernel.blocks().create_document(lead, DocumentKind::Conversation, None).unwrap();
        let seed = kernel.blocks().insert_block_as(lead, None, None, Role::User, BlockKind::Text,
            "Review the replies", Status::Done, ContentType::Plain, Some(player)).unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.grant(Capability::Drive);
        binding.grant(Capability::Drift);
        broker.set_binding(lead, binding).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(kernel, lead).await;
        if kernel.kernel_db().lock().actor_instance(lead).unwrap().is_none() {
            kernel.kernel_db().lock().start_actor_instance(lead).unwrap();
        }
        let caller = KjCaller::new(Invocation::new(player, Some(lead), SessionId::new()));
        let snapshot = dispatcher.dispatch(&argv(&["wait", "--on", "@replies", "--timeout", "0"]), &caller).await;
        let KjResult::Ok { data: Some(data), .. } = snapshot else { panic!("reply snapshot: {snapshot:?}") };
        Self { dispatcher, lead, player, seed, cursor: data["cursor"].as_str().unwrap().into() }
    }

    fn kernel(&self) -> &Arc<Kernel> { self.dispatcher.kernel() }

    fn reserved_replies(&self, count: usize) -> Vec<ActorDelivery> {
        fn issuing(db: &KernelDb, context: ContextId, actor: PrincipalId) -> Invocation {
            let now = kaijutsu_types::now_millis() as i64;
            let epoch = db.begin_continuation(context, now).unwrap().epoch;
            let turn = kaijutsu_types::TurnId::new();
            db.begin_turn(&TurnStart { turn_id: turn, context_id: context, performer: actor,
                role: crate::model_resolution::MODEL.into(), provider: "mock".into(), model: "fixture".into(), started_at: now }).unwrap();
            let mut inv = Invocation::new(actor, Some(context), SessionId::new());
            inv.bind_turn(turn, Some(epoch));
            inv
        }
        let actor = PrincipalId::new();
        let worker = register_context_with_model(&self.dispatcher, Some("worker"), Some(self.lead), actor, &[]);
        let kernel = self.kernel();
        kernel.blocks().create_document(worker, DocumentKind::Conversation, None).unwrap();
        let (lead_call, worker_call) = {
            let db = kernel.kernel_db().lock();
            if db.actor_instance(worker).unwrap().is_none() { db.start_actor_instance(worker).unwrap(); }
            (issuing(&db, self.lead, self.player), issuing(&db, worker, actor))
        };
        let mut replies = Vec::new();
        for i in 1..=count {
            let goal = kernel.kernel_db().lock().reserve_actor_assignment(&lead_call, worker, &format!("Check fixture {i}")).unwrap();
            self.deliver(&goal);
            replies.push(kernel.kernel_db().lock().reserve_actor_reply(&worker_call, Some(goal.assignment),
                &format!("Result fixture {i}")).unwrap());
        }
        let now = kaijutsu_types::now_millis() as i64;
        let db = kernel.kernel_db().lock();
        db.finish_turn(lead_call.turn.unwrap(), now, "end_turn").unwrap();
        // The worker turn must remain current until all reserved replies deliver.
        replies
    }

    fn deliver(&self, reply: &ActorDelivery) -> BlockId {
        self.kernel().blocks().insert_authorized_actor_drift(reply, None, |_| Ok(())).unwrap().unwrap()
    }

    fn yield_batch(&self, more: &str) -> Vec<StreamEvent> {
        yield_shell_batch(&[&format!("kj yield --wake-on '@replies' --since '{}' --expires 5m{more}", self.cursor)])
    }

    fn turn(&self, epoch: Option<i64>) -> kaijutsu_types::TurnId {
        match self.kernel().request_turn(TurnRequest { context_id: self.lead, after_block_id: self.seed,
            content: String::new(), principal_id: self.player, continuation_epoch: epoch, score: None }).unwrap()
        {
            TurnAdmission::Accepted { turn_id, .. } => turn_id,
            TurnAdmission::AlreadyActive => panic!("lead did not go idle"),
        }
    }

    fn receipts(&self) -> Vec<(String, String, Option<String>)> {
        let db = self.kernel().kernel_db().lock();
        let mut stmt = db.conn_for_ledger().prepare("SELECT wake_id,state,message_id FROM selection_wakes WHERE context_id=?1").unwrap();
        stmt.query_map([self.lead.to_hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap()
    }
}

async fn ended(sub: &mut crate::flows::Subscription<TurnFlow>, expected: kaijutsu_types::TurnId) {
    let event = tokio::time::timeout(WAIT, sub.recv()).await.expect("turn did not complete").unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed { turn_id, .. } if turn_id == expected), "{:?}", event.payload);
}

#[tokio::test]
async fn reply_wake_seen_prefix_cannot_mask_unseen_reply() {
    seen_prefix(1, false).await;
}

#[tokio::test]
async fn reply_wake_seen_page_cannot_mask_unseen_reply() {
    seen_prefix(64, false).await;
}

#[tokio::test]
async fn reply_wake_seen_prefix_in_an_independent_turn_cannot_mask_unseen_reply() {
    seen_prefix(1, true).await;
}

async fn seen_prefix(seen: usize, independent_turn: bool) {
    let rig = Rig::new().await;
    let mut replies = rig.reserved_replies(seen + 1);
    let unseen = replies.pop().unwrap();
    let mut script = vec![rig.yield_batch("")];
    if independent_turn { script.push(text_reply("saw the earlier replies")); }
    script.push(text_reply("resumed once"));
    let (mock, held) = MockClient::new("unexpected extra inference")
        .with_scripted_stream(script).holding_call(usize::from(independent_turn));
    let (mock, sent) = mock.recording_sent_messages();
    let kernel = rig.kernel();
    kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
    let mut requested = kernel.turn_flows().subscribe("turn.requested");
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let epoch = if independent_turn {
        ended(&mut completed, rig.turn(None)).await;
        requested.try_recv().expect("initial arm turn");
        let rows = rig.receipts();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "armed");
        kernel.kernel_db().lock().continuation_epoch(rig.lead).unwrap()
    } else { None };
    for reply in &replies { rig.deliver(reply); }
    let receiving = rig.turn(epoch);
    requested.try_recv().expect("receiving turn");
    tokio::time::timeout(WAIT, held.entered.notified()).await.unwrap();
    let block = rig.deliver(&unseen);
    held.release.notify_one();
    ended(&mut completed, receiving).await;
    let receipt = rig.receipts();
    assert_eq!(receipt.len(), 1);
    assert_ne!(receipt[0].1, "coalesced", "an unseen reply was suppressed by {seen} seen replies: {receipt:?}");
    let resumed = tokio::time::timeout(WAIT, requested.recv()).await.expect("unseen reply did not wake").unwrap();
    let TurnFlow::Requested { turn_id, after_block_id, .. } = resumed.payload else { panic!("unexpected wake event") };
    assert_eq!(after_block_id, block);
    ended(&mut completed, turn_id).await;
    assert_eq!(sent.lock().len(), 2 + usize::from(independent_turn));
    assert_eq!(rig.receipts()[0].2.as_deref(), Some(unseen.id.to_hex().as_str()));
    assert!(requested.try_recv().is_none(), "one receipt admits only one turn");
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn reply_wake_rearm_in_independent_same_epoch_turn_refuses_with_existing_id() {
    let rig = Rig::new().await;
    let (mock, sent) = MockClient::new("unexpected extra inference")
        .with_scripted_stream(vec![rig.yield_batch(""), rig.yield_batch(""), text_reply("second turn stayed usable")])
        .recording_sent_messages();
    let kernel = rig.kernel();
    kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    ended(&mut completed, rig.turn(None)).await;
    let before = rig.receipts();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].1, "armed");
    let epoch = kernel.kernel_db().lock().continuation_epoch(rig.lead).unwrap().unwrap();
    ended(&mut completed, rig.turn(Some(epoch))).await;
    assert_eq!(rig.receipts(), before, "refusal must retain the existing budget unchanged");
    assert_eq!(sent.lock().len(), 3, "the refused second yield must not end its turn");
    let blocks = kernel.blocks().block_snapshots(rig.lead).unwrap();
    assert!(blocks.iter().any(|b| b.kind == BlockKind::ToolResult && b.is_error
        && b.content.contains(&before[0].0) && b.content.contains("wake-status") && b.content.contains("wake-cancel")),
        "the second shell result must name the active arm and the inspection and cancellation commands: {:?}",
        blocks.iter().filter(|b| b.kind == BlockKind::ToolResult).map(|b| &b.content).collect::<Vec<_>>());
    kernel.shutdown_runtime_worker().await.unwrap();
}

async fn arm_and_pause_next_window(rig: &Rig, mock: MockClient) -> (i64, Arc<crate::vfs::backends::faulty::Faults>) {
    use crate::vfs::backends::faulty::FaultyBackend;
    use std::path::Path;

    let kernel = rig.kernel();
    let provider = Provider::Mock(mock);
    kernel.llm().write().await.register("mock", Arc::new(provider.clone()));
    let epoch = kernel.kernel_db().lock().begin_continuation(rig.lead, kaijutsu_types::now_millis() as i64).unwrap().epoch;
    let mut turn = TurnParams::for_test(kernel, provider, rig.lead, rig.seed, rig.player);
    turn.tools = build_tool_definitions(kernel, rig.lead, rig.player).await.unwrap();
    turn.continuation_epoch = Some(epoch);
    turn.origin = TurnOrigin::Interactive;
    // Await the real model shell and its whole drain before controlling the next sweep.
    tokio::time::timeout(WAIT, turn.run()).await.unwrap();
    let before = rig.receipts();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].1, "armed");

    let policy = Path::new("/config/kernel/gate.toml");
    let (backend, faults) = FaultyBackend::new();
    assert!(kernel.vfs().mount("/config/kernel", backend).await);
    kernel.vfs().write_all(policy, b"[global]\nuncovered = 'allow'\n").await.unwrap();
    kernel.vfs().write_all(Path::new("/config/kernel/continuation.toml"), b"[gate_resume]\nwindow_secs = 1800\n").await.unwrap();
    faults.pause_next_read("continuation.toml");
    (epoch, faults)
}

#[tokio::test]
async fn reply_wake_scan_does_not_block_another_contexts_approval_or_shutdown() {
    let rig = Rig::new().await;
    let kernel = rig.kernel();
    let mock = MockClient::new("unexpected wake").with_scripted_stream(vec![rig.yield_batch("")]);
    let (_, faults) = arm_and_pause_next_window(&rig, mock).await;
    kernel.start_approval_delivery().unwrap();
    tokio::time::timeout(WAIT, faults.paused()).await.expect("the recovery scan reached the window read");

    let receipt = crate::runtime::approval_resume::approved_echo_in_new_context(&rig.dispatcher);
    let outcome = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let row = kernel.shell_operations().get(&receipt.operation_id, receipt.context_id).unwrap().unwrap();
            if let Some(envelope) = row.envelope { break envelope; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await;
    // On failure let the old worker unwind before reporting the blocked receipt.
    if outcome.is_err() { faults.release(); }
    tokio::time::timeout(WAIT, kernel.shutdown_runtime_worker()).await
        .expect("a stalled wake scan held shutdown").unwrap();
    let envelope = outcome.expect("a stalled wake scan held an unrelated approved command");
    assert_eq!(envelope.exit_code, Some(0));
    assert_eq!(rig.receipts()[0].1, "armed");
}

#[tokio::test]
async fn reply_wake_cannot_spend_self_drive_after_the_gate_changes() {
    use crate::runtime::selection_wake::reconsider;
    let rig = Rig::new().await;
    let reply = rig.reserved_replies(1).pop().unwrap();
    let (mock, sent) = MockClient::new("unexpected wake")
        .with_scripted_stream(vec![rig.yield_batch("")]).recording_sent_messages();
    let kernel = rig.kernel();
    let mut requested = kernel.turn_flows().subscribe("turn.requested");
    let (epoch, faults) = arm_and_pause_next_window(&rig, mock).await;
    let before = rig.receipts();
    let policy = std::path::Path::new("/config/kernel/gate.toml");
    let earlier = reconsider(kernel, rig.lead);
    tokio::pin!(earlier);
    // On the defective path the scan loads the old allow, then parks reading the window.
    // A scan that needs no authorization yet can either finish or park without a reply.
    let parked = tokio::time::timeout(WAIT, async {
        tokio::select! {
            _ = &mut earlier => false,
            _ = faults.paused() => true,
        }
    }).await.unwrap();
    kernel.vfs().write_all(policy, b"[global]\nuncovered = 'allow'\nask = ['kj drive']\n").await.unwrap();
    rig.deliver(&reply);
    faults.release();
    if parked { tokio::time::timeout(WAIT, earlier).await.unwrap(); }
    assert!(requested.try_recv().is_none(), "pre-reply scan authorized a turn with stale policy");
    assert_eq!(rig.receipts(), before, "a pre-reply scan cannot decide a later delivery");
    assert!(kernel.kernel_db().lock().automatic_resume_allowed(rig.lead, epoch,
        kaijutsu_types::now_millis() as i64, 1_800_000).unwrap(), "pre-reply scan spent the yield");

    tokio::time::timeout(WAIT, reconsider(kernel, rig.lead)).await.unwrap();
    assert_eq!(rig.receipts()[0].1, "declined");
    assert!(requested.try_recv().is_none(), "revoked drive still requested a turn");
    assert!(kernel.kernel_db().lock().automatic_resume_allowed(rig.lead, epoch,
        kaijutsu_types::now_millis() as i64, 1_800_000).unwrap(), "refusing this wake spent the yield");
    assert_eq!(sent.lock().len(), 1);
    assert!(kernel.kernel_db().lock().list_unresolved_asks().unwrap().is_empty());
    kernel.shutdown_runtime_worker().await.unwrap();
}
