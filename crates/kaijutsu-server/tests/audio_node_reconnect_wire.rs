//! What a reconnect does to an audio node's registration.
//!
//! An audio daemon that reads `Connected` while the kernel holds no node for
//! it plays nothing and reports nothing wrong. So a refused attach ends the
//! actor, a lost connection dials again, and `Connected` is announced only
//! with the node registered. An ordinary peer's presence stays best-effort.

use crate::common;
use common::*;

use std::time::Duration;

use kaijutsu_client::{ActorHandle, AudioNodeInvocation, CallError, ConnectionStatus, NotReadyReason, PeerConfig};
use tokio::sync::broadcast::Receiver;

use crate::peer_authority_wire::{Extra, World, world};
use crate::reconnect_fsm::CuttableProxy;

const NODE: Extra = Extra { name: "node", character: Some("audio/example"), retired: false };
const OTHER: Extra = Extra { name: "other", character: Some("other"), retired: false };

const WAIT: Duration = Duration::from_secs(20);

fn peer(nick: &str) -> PeerConfig {
    PeerConfig { nick: nick.to_string(), instance: format!("{nick}-one") }
}

/// The daemon's end of a registration. Kept alive by the test, as audiod keeps it.
fn requests() -> (std::sync::mpsc::Sender<AudioNodeInvocation>, std::sync::mpsc::Receiver<AudioNodeInvocation>) {
    std::sync::mpsc::channel()
}

fn connected(s: &ConnectionStatus) -> bool {
    matches!(s, ConnectionStatus::Connected { .. })
}

fn settled(s: &ConnectionStatus) -> bool {
    connected(s) || matches!(s, ConnectionStatus::Terminal { .. })
}

async fn wait_connected(actor: &ActorHandle) {
    let mut status = actor.watch_status();
    let seen = tokio::time::timeout(WAIT, status.wait_for(settled)).await.expect("settles").unwrap().clone();
    assert!(connected(&seen), "{seen:?}");
}

/// Every transition from here to the first `Connected` or `Terminal`.
async fn until_settled(rx: &mut Receiver<ConnectionStatus>) -> ConnectionStatus {
    tokio::time::timeout(WAIT, async {
        loop {
            let status = rx.recv().await.expect("no transition is missed");
            if settled(&status) {
                return status;
            }
        }
    })
    .await
    .expect("the actor settles")
}

async fn until_cooldown(rx: &mut Receiver<ConnectionStatus>) {
    tokio::time::timeout(WAIT, async {
        while !matches!(rx.recv().await.expect("no transition is missed"), ConnectionStatus::Cooldown { .. }) {}
    })
    .await
    .expect("the actor cools down");
}

/// Cut the transport and wait until the actor is cooling down. An idle actor
/// learns of a cut at its next ping, up to 30 s away, so calls find it sooner.
async fn outage(proxy: &CuttableProxy, actor: &ActorHandle, rx: &mut Receiver<ConnectionStatus>) {
    proxy.cut();
    tokio::time::timeout(Duration::from_secs(45), async {
        while matches!(actor.current_status(), ConnectionStatus::Connected { .. }) {
            let _ = tokio::time::timeout(Duration::from_secs(3), actor.whoami()).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the actor notices the cut");
    until_cooldown(rx).await;
}

fn assert_refused(status: &ConnectionStatus, why: &str) {
    match status {
        ConnectionStatus::Terminal { reason } => {
            assert!(
                (reason.contains("refused audio node") || reason.contains("kaijutsu-audio refused"))
                    && (reason.contains(why) || reason.contains("refused")),
                "{reason}"
            )
        }
        other => panic!("a refused audio node must end the actor, got {other:?}"),
    }
}

fn nodes(w: &World) -> usize {
    w.kernel.kernel.audio_nodes().read().instances_of("audio/example").len()
}

/// Wait for the kernel to drop what a dead connection had registered.
async fn wait_unregistered(w: &World) {
    tokio::time::timeout(WAIT, async {
        while nodes(w) != 0 || !w.kernel.kernel.list_peers().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the kernel reaps a dead connection's registration");
}

#[test]
fn a_node_refused_on_reconnect_ends_the_actor() {
    run_local(|| async {
        let w = world(&[NODE]).await;
        let proxy = CuttableProxy::start(w.addr).await;
        let actor = w.audio_actor(proxy.addr, "node", "audiod");
        wait_connected(&actor).await;
        let (tx, _requests) = requests();
        actor.attach_audio_node(peer("audio/example"), tx).await.expect("the live character attaches");

        let mut statuses = actor.subscribe_status();
        outage(&proxy, &actor, &mut statuses).await;
        {
            let db = w.kernel.kernel_db.lock();
            let node = db.get_character_by_name("audio/example").unwrap().expect("the node's character");
            assert!(db.retire_character(node.principal_id, 1).unwrap());
        }
        proxy.restore();

        assert_refused(&until_settled(&mut statuses).await, "refused");
        assert!(matches!(actor.whoami().await, Err(CallError::PermanentlyFailed(_))));
    });
}

/// The control for the test above: the same outage with nothing refused.
#[test]
fn a_lost_connection_brings_the_node_back() {
    run_local(|| async {
        let w = world(&[NODE]).await;
        let proxy = CuttableProxy::start(w.addr).await;
        let actor = w.audio_actor(proxy.addr, "node", "audiod");
        wait_connected(&actor).await;
        let (tx, _requests) = requests();
        actor.attach_audio_node(peer("audio/example"), tx).await.unwrap();

        let mut statuses = actor.subscribe_status();
        outage(&proxy, &actor, &mut statuses).await;
        wait_unregistered(&w).await;
        proxy.restore();

        let status = until_settled(&mut statuses).await;
        assert!(connected(&status), "an outage is not a refusal: {status:?}");
        assert_eq!(nodes(&w), 1, "Connected means the kernel holds the node");
    });
}

#[test]
fn a_node_declared_while_connecting_is_registered_before_connected() {
    run_local(|| async {
        let w = world(&[NODE]).await;
        let actor = w.audio_actor(w.addr, "node", "audiod");
        let mut statuses = actor.subscribe_status();
        let (tx, _requests) = requests();
        let early = actor.attach_audio_node(peer("audio/example"), tx).await;
        assert!(matches!(early, Err(CallError::NotReady(NotReadyReason::Connecting { .. }))), "{early:?}");

        let status = until_settled(&mut statuses).await;
        assert!(connected(&status), "{status:?}");
        assert_eq!(nodes(&w), 1, "Connected means the kernel holds the node");
    });
}

#[test]
fn a_node_declared_while_connecting_and_refused_never_reads_connected() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let actor = w.actor(w.addr, "other", "audiod");
        let mut statuses = actor.subscribe_status();
        let (tx, _requests) = requests();
        let early = actor.attach_audio_node(peer("audio/example"), tx).await;
        assert!(matches!(early, Err(CallError::NotReady(NotReadyReason::Connecting { .. }))), "{early:?}");

        assert_refused(&until_settled(&mut statuses).await, "not the character");
    });
}

#[test]
fn a_node_declared_in_cooldown_and_refused_never_reads_connected() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let proxy = CuttableProxy::start(w.addr).await;
        proxy.cut();
        let actor = w.actor(proxy.addr, "other", "audiod");
        let mut statuses = actor.subscribe_status();
        until_cooldown(&mut statuses).await;
        let (tx, _requests) = requests();
        let early = actor.attach_audio_node(peer("audio/example"), tx).await;
        assert!(matches!(early, Err(CallError::NotReady(NotReadyReason::Cooldown { .. }))), "{early:?}");
        proxy.restore();

        assert_refused(&until_settled(&mut statuses).await, "not the character");
    });
}

#[test]
fn an_ordinary_peer_refused_on_reconnect_stays_connected() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let proxy = CuttableProxy::start(w.addr).await;
        let actor = w.actor(proxy.addr, "other", "window");
        wait_connected(&actor).await;
        actor.attach_peer(peer("example-app")).await.unwrap();

        let mut statuses = actor.subscribe_status();
        outage(&proxy, &actor, &mut statuses).await;
        wait_unregistered(&w).await;
        // Someone else takes the nick during the outage, so the kernel
        // refuses the re-attach.
        let (_client, root) = w.handle("root").await;
        root.attach_peer(&PeerConfig { nick: "example-app".into(), instance: "taker".into() }).await.unwrap();
        proxy.restore();

        let status = until_settled(&mut statuses).await;
        assert!(connected(&status), "presence is best-effort: {status:?}");
        let held: Vec<String> = actor.list_peers().await.expect("calls still work").into_iter().map(|p| p.nick).collect();
        assert_eq!(held, ["example-app"], "only the taker's entry");
    });
}
