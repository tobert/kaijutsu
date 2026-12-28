//! A block or turn-events subscriber whose callbacks keep failing is
//! disconnected, so it reconnects and subscribes again. The editor bridge's
//! case is in `editor_wire`.

use std::rc::Rc;
use std::time::Duration;

use capnp::capability::Promise;
use kaijutsu_client::kaijutsu_capnp::{block_events, turn_events};
use kaijutsu_client::{ServerEvent, turn_events_channel};
use kaijutsu_types::{BlockEventFilter, ContextId, PrincipalId, Role};

use crate::common::{self, connect_client, create_context, run_local};
use crate::turn_events_wire::assign_turn_identity;

fn broken() -> Promise<(), capnp::Error> {
    Promise::err(capnp::Error::failed("this renderer is broken".into()))
}

/// Every block push comes back as an error. The methods left to the generated
/// default answer `Unimplemented`, which this bridge counts as a failure too.
struct FailingBlockEvents;

#[allow(refining_impl_trait)]
impl block_events::Server for FailingBlockEvents {
    fn on_block_inserted(self: Rc<Self>, _: block_events::OnBlockInsertedParams, _: block_events::OnBlockInsertedResults) -> Promise<(), capnp::Error> {
        broken()
    }
    fn on_block_status_changed(self: Rc<Self>, _: block_events::OnBlockStatusChangedParams, _: block_events::OnBlockStatusChangedResults) -> Promise<(), capnp::Error> {
        broken()
    }
}

struct FailingTurnEvents;

#[allow(refining_impl_trait)]
impl turn_events::Server for FailingTurnEvents {
    fn on_turn_started(self: Rc<Self>, _: turn_events::OnTurnStartedParams, _: turn_events::OnTurnStartedResults) -> Promise<(), capnp::Error> {
        broken()
    }
    fn on_turn_completed(self: Rc<Self>, _: turn_events::OnTurnCompletedParams, _: turn_events::OnTurnCompletedResults) -> Promise<(), capnp::Error> {
        broken()
    }
    fn on_turn_failed(self: Rc<Self>, _: turn_events::OnTurnFailedParams, _: turn_events::OnTurnFailedResults) -> Promise<(), capnp::Error> {
        broken()
    }
}

async fn wait_for_turn_end(rx: &mut tokio::sync::broadcast::Receiver<ServerEvent>, context: ContextId) {
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
            Ok(Ok(ServerEvent::TurnCompleted { context_id, .. })) if context_id == context => return,
            Ok(Ok(ServerEvent::TurnFailed { error, .. })) => panic!("the mock turn failed: {error}"),
            Ok(Ok(_)) => continue,
            other => panic!("no turn outcome: {other:?}"),
        }
    }
}

/// Both bridges share one wait: the server's failure streak is 15 s of real time.
#[test]
fn a_subscriber_whose_block_or_turn_callbacks_keep_failing_is_disconnected() {
    run_local(|| async {
        let (addr, server) = common::start_server_with_mock_llm_kernel_handle().await;
        let driver_client = connect_client(addr).await;
        let (driver, _) = driver_client.bind_kernel().await.unwrap();
        let player = driver_client.whoami().await.unwrap().principal_id;
        let context = create_context(&driver, "failing-subscriber").await.unwrap();
        let elsewhere = create_context(&driver, "failing-subscriber-elsewhere").await.unwrap();
        assign_turn_identity(&server, context, PrincipalId::new());
        driver.join_context(context, "test").await.unwrap();
        let (turns, mut outcomes) = turn_events_channel(64);
        driver.subscribe_turn_events(turns).await.unwrap();

        // Filtered to one context, so the bridge skips events from any other.
        let blocks_client = connect_client(addr).await;
        let (blocks, _) = blocks_client.bind_kernel().await.unwrap();
        let filter = BlockEventFilter { context_ids: vec![context], ..Default::default() };
        blocks
            .subscribe_blocks_filtered(capnp_rpc::new_client(FailingBlockEvents), &filter, "failing-blocks")
            .await
            .unwrap();

        let turns_client = connect_client(addr).await;
        let (turns_victim, _) = turns_client.bind_kernel().await.unwrap();
        turns_victim.subscribe_turn_events(capnp_rpc::new_client(FailingTurnEvents)).await.unwrap();

        driver.prompt("write a phrase", context).await.expect("prompt accepted");
        wait_for_turn_end(&mut outcomes, context).await;
        assert!(blocks.list_contexts().await.is_ok(), "a short run of failures is tolerated");
        assert!(turns_victim.list_contexts().await.is_ok(), "a short run of failures is tolerated");

        tokio::time::sleep(Duration::from_secs(16)).await;
        // A skipped event is not a delivery, so it must not end the run of failures.
        let skipped = kaijutsu_client::AuthorBlock::text(elsewhere, player, Role::User, "not for the filtered feed".to_string());
        driver.author_block(&skipped).await.expect("author_block");
        driver.prompt("write another phrase", context).await.expect("prompt accepted");

        for (name, victim) in [("block", &blocks), ("turn-events", &turns_victim)] {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while victim.list_contexts().await.is_ok() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "a {name} subscriber whose callbacks fail was never disconnected"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        driver.list_contexts().await.expect("the healthy connection keeps working");
        server.kernel.shutdown_runtime_worker().await.unwrap();
    });
}
