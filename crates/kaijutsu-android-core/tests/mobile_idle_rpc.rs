//! Count transcript and catalog RPCs through the Android session over SSH.

use kaijutsu_android_core::{MobileConnectConfig, MobileConnectionState, MobileSession, MobileTranscriptSnapshot, generate_ed25519_keypair};
use kaijutsu_server::{AuthDb, KeyRole, SshServer, SshServerConfig};
use kaijutsu_types::{BlockKind, ContentType, ContextId, DocKind, Role, Status};
use russh::keys::PublicKey;
use std::sync::{Arc, atomic::{AtomicU64, Ordering::Relaxed}};
use std::time::{Duration, Instant};
use tracing::{Event, Metadata, Subscriber, field::{Field, Visit}, span::{Attributes, Id, Record}};

#[derive(Default)]
struct ReadCounts {
    catalog: AtomicU64,
    version: AtomicU64,
    blocks: AtomicU64,
    subscribe: AtomicU64,
    text: AtomicU64,
}

struct CountRpcs {
    reads: Arc<ReadCounts>,
    next_id: AtomicU64,
}

impl Subscriber for CountRpcs {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span() && metadata.name() == "rpc"
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        attrs.record(&mut RpcMethod(&self.reads));
        Id::from_u64(self.next_id.fetch_add(1, Relaxed) + 1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

struct RpcMethod<'a>(&'a ReadCounts);

impl Visit for RpcMethod<'_> {
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() != "method" {
            return;
        }
        let count = match value {
            "list_contexts" => &self.0.catalog,
            "get_context_version" => &self.0.version,
            "get_blocks" => &self.0.blocks,
            "subscribe_context" => &self.0.subscribe,
            "read_text" => &self.0.text,
            _ => return,
        };
        count.fetch_add(1, Relaxed);
    }
}

fn poll_until(
    session: &MobileSession,
    context: &str,
    mut token: Option<String>,
    description: &str,
    ready: impl Fn(&MobileTranscriptSnapshot) -> bool,
) -> MobileTranscriptSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(snapshot) = session.poll_transcript(context, token.as_deref()).expect(description) {
            if ready(&snapshot) {
                return snapshot;
            }
            assert!(snapshot.fresh_public_replies.is_empty(), "unexpected speech while waiting for {description}");
            token = snapshot.refresh_token;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {description}");
        std::thread::yield_now();
    }
}

#[test]
fn idle_reads_skip_redundant_payloads() {
    let reads = Arc::new(ReadCounts::default());
    tracing::subscriber::set_global_default(CountRpcs {
        reads: reads.clone(),
        next_id: AtomicU64::new(0),
    }).expect("this integration binary owns its RPC counter");

    let temp = tempfile::tempdir().expect("temporary mobile state");
    let auth_path = temp.path().join("auth.db");
    let key = generate_ed25519_keypair("tablet-test").expect("generate test key");
    let public = PublicKey::from_openssh(&key.public_key_openssh).expect("parse test public key");
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = kaijutsu_kernel::spawn_kaish_thread("mobile-idle-test", move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "reader");
            let owner = kaijutsu_kernel::KernelDb::open(&config.data_dir.as_ref().unwrap().join("kernel.db"))
                .unwrap().get_character_by_name("reader").unwrap().unwrap().principal_id;
            let auth = AuthDb::open(&auth_path).unwrap();
            let fingerprint = auth.add_key(owner, &public, Some("tablet-test")).unwrap();
            auth.set_key_role(&fingerprint, KeyRole::User).unwrap();
            drop(auth);
            config.auth_db_path = Some(auth_path);

            let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                SshServer::new(config).run_on_listener_with_kernel_sink(listener, kernel_tx).await.unwrap();
            });
            ready_tx.send((addr, kernel_rx.await.unwrap(), fingerprint)).unwrap();
            let _ = stop_rx.await;
        });
    }).expect("start test server thread");

    let (addr, kernel, fingerprint) = ready_rx.recv_timeout(Duration::from_secs(30))
        .expect("test server ready");
    let session = MobileSession::connect(MobileConnectConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "reader".into(),
        private_key_openssh: key.private_key_openssh,
        known_hosts_path: Some(temp.path().join("known_hosts").display().to_string()),
        cas_cache_dir: Some(temp.path().join("cas").display().to_string()),
        pinned_fingerprint: None,
        insecure: false,
        surface_instance: None,
        surface_label: None,
    }).expect("spawn mobile session");
    assert!(matches!(session.wait_connected(10_000).expect("connect and seed ledger"),
        MobileConnectionState::Connected { .. }));

    let before_catalog = reads.catalog.load(Relaxed);
    let catalog = session.list_contexts().expect("explicit catalog refresh");
    let after_catalog = reads.catalog.load(Relaxed);
    let context = &catalog.iter().find(|ctx| ctx.is_root_console)
        .expect("test console listed").context_id;
    let asks = session.list_asks(false).expect("read seeded open ledger");
    let after_asks = reads.catalog.load(Relaxed);

    let ctx = ContextId::parse(context).expect("parse context ID");
    let id = kernel.documents.insert_block(ctx, None, None, Role::User, BlockKind::Text,
        "Settled note.", Status::Done, ContentType::Plain).expect("plant settled text");
    let newer = kernel.documents.insert_block(ctx, None, Some(&id), Role::Model, BlockKind::Text,
        "Earlier reply.", Status::Done, ContentType::Plain).expect("plant settled history after the older row");
    let before_baseline = reads.blocks.load(Relaxed);
    let before_subscribe = reads.subscribe.load(Relaxed);
    let baseline = session.refresh_transcript(context, true).expect("hydrate transcript");
    let baseline_keyframes = reads.blocks.load(Relaxed) - before_baseline;
    let baseline_subscriptions = reads.subscribe.load(Relaxed) - before_subscribe;
    let before_idle = (reads.version.load(Relaxed), reads.blocks.load(Relaxed));

    let token = baseline.refresh_token.as_deref().expect("settled view has a token");
    let idle = (0..2).map(|_| session.poll_transcript(context, Some(token)).expect("poll settled transcript"))
        .collect::<Vec<_>>();
    let after_idle = (reads.version.load(Relaxed), reads.blocks.load(Relaxed));

    kernel.documents.replace_text_as(ctx, &id, "Edited note.", None).expect("edit the older row");
    let changed = poll_until(&session, context, Some(token.to_owned()), "edited older row", |snapshot| {
        snapshot.blocks.iter().any(|block| block.id == id.to_key() && block.text.contains("Edited note."))
    });
    let after_change = reads.blocks.load(Relaxed);
    let forced = session.refresh_transcript(context, true).expect("force same-version refresh");
    let after_force = reads.blocks.load(Relaxed);

    let recovered = session.poll_transcript(context, Some(token))
        .expect("poll with superseded token").expect("superseded token needs a snapshot");
    session.suspend().expect("suspend test session");
    let offline = session.poll_transcript(context, recovered.refresh_token.as_deref());
    let offline_reply = kernel.documents.insert_block(ctx, None, Some(&newer), Role::Model, BlockKind::Text,
        "Reply while offline.", Status::Done, ContentType::Plain).expect("write while suspended");
    let before_resume = reads.blocks.load(Relaxed);
    session.resume().expect("resume test session");
    assert!(matches!(session.wait_connected(10_000).expect("reconnect"),
        MobileConnectionState::Connected { .. }));
    let resumed = session.poll_transcript(context, recovered.refresh_token.as_deref())
        .expect("poll across reconnect").expect("new connection needs a snapshot");
    let after_resume = reads.blocks.load(Relaxed);
    let before_running_text = reads.text.load(Relaxed);

    let reply = kernel.documents.insert_block(ctx, None, Some(&offline_reply), Role::Model, BlockKind::Text,
        "Model reply.", Status::Running, ContentType::Plain).expect("plant running model reply");
    let reply_key = reply.to_key();
    let running = poll_until(&session, context, resumed.refresh_token.clone(), "running model reply", |snapshot| {
        snapshot.blocks.iter().any(|block| block.id == reply_key && block.status == "running"
            && block.text.contains("Model reply."))
    });
    let running_version = kernel.documents.version(ctx).expect("running version");
    // Poll an active model block through the real text RPC even with no new tail.
    let still_running = session.poll_transcript(context, running.refresh_token.as_deref())
        .expect("poll active model text");
    let after_running = reads.blocks.load(Relaxed);
    let running_text_reads = reads.text.load(Relaxed) - before_running_text;
    assert_eq!(kernel.documents.version(ctx).unwrap(), running_version);
    let running_token = match &still_running {
        Some(snapshot) => snapshot.refresh_token.clone(),
        None => running.refresh_token.clone(),
    };
    kernel.documents.set_status(ctx, &reply, Status::Done).expect("settle model reply");
    let settled = poll_until(&session, context, running_token, "settled model reply", |snapshot| {
        snapshot.blocks.iter().any(|block| block.id == reply_key && block.status == "done")
    });
    let after_settlement = reads.blocks.load(Relaxed);
    let idle_after_reply = session.poll_transcript(context, settled.refresh_token.as_deref())
        .expect("poll settled reply again");

    // Fault fixture: replace a standalone test document at the same ID.
    // Context history cannot be deleted; use a document with no context row.
    let restored_ctx = ContextId::new();
    let restored_key = restored_ctx.to_string();
    kernel.documents.create_document(restored_ctx, DocKind::File, None).unwrap();
    let old_id = kernel.documents.insert_block(restored_ctx, None, None, Role::User,
        BlockKind::Text, "Earlier body.", Status::Done, ContentType::Plain).unwrap();
    kernel.documents.append_text(restored_ctx, &old_id, " Later edit.").unwrap();
    let higher = kernel.documents.version(restored_ctx).unwrap();
    let before_switch = reads.blocks.load(Relaxed);
    let before_recovery = session.poll_transcript(&restored_key, settled.refresh_token.as_deref())
        .expect("switch to the standalone document").expect("another context needs a snapshot");
    let switch_keyframes = reads.blocks.load(Relaxed) - before_switch;
    kernel.documents.delete_document(restored_ctx).expect("replace standalone fixture only");
    kernel.documents.create_document(restored_ctx, DocKind::File, None).unwrap();
    kernel.documents.insert_block(restored_ctx, None, None, Role::User,
        BlockKind::Text, "Recovered body.", Status::Done, ContentType::Plain).unwrap();
    assert!(kernel.documents.version(restored_ctx).unwrap() < higher);
    let forced_recovery = session.refresh_transcript(&restored_key, true);
    let tokenless_recovery = session.poll_transcript(&restored_key, None);

    let before_revocation = session.refresh_transcript(context, true).expect("restore the console view");
    let live_token = before_revocation.refresh_token.as_deref().expect("settled console token");
    assert!(AuthDb::open(temp.path().join("auth.db")).unwrap().remove_key(&fingerprint).unwrap());
    let revoked = session.poll_transcript(context, Some(live_token));
    drop(session);
    drop(kernel);
    stop_tx.send(()).expect("stop test server");
    server.join().expect("join test server");

    assert!(asks.is_empty(), "fixture must have an empty open ledger");
    assert!(baseline.blocks.iter().any(|block| block.text.contains("Settled note.")));
    assert!(baseline.fresh_public_replies.is_empty());
    assert!(changed.blocks.iter().any(|block| block.id == newer.to_key() && block.text.contains("Earlier reply.")));
    assert!(!changed.blocks.iter().any(|block| block.text.contains("Settled note.")));
    assert!(changed.fresh_public_replies.is_empty());
    assert_eq!(forced.blocks, changed.blocks);
    assert!(forced.fresh_public_replies.is_empty());
    assert!(idle.iter().all(Option::is_none), "unchanged replies carry no snapshot");
    assert_eq!(recovered.blocks, forced.blocks);
    assert!(resumed.blocks.iter().any(|block| block.id == offline_reply.to_key() && block.text.contains("Reply while offline.")));
    assert!(recovered.blocks.iter().all(|block| resumed.blocks.contains(block)));
    assert!(resumed.fresh_public_replies.is_empty());
    assert!(running.fresh_public_replies.is_empty());
    if let Some(snapshot) = still_running {
        assert_eq!(snapshot.blocks, running.blocks);
        assert!(snapshot.fresh_public_replies.is_empty());
    }
    assert_eq!(settled.fresh_public_replies.len(), 1);
    assert_eq!(settled.fresh_public_replies[0].block_id, reply_key);
    assert_eq!(settled.fresh_public_replies[0].text, "Model reply.");
    assert!(idle_after_reply.is_none());
    assert!(offline.is_err(), "a failed read is not an unchanged result");
    assert!(revoked.is_err(), "an applied token cannot outlive the key's read access");

    assert_eq!(before_recovery.context_id, restored_key);
    assert!(before_recovery.blocks.iter().any(|block| block.text.contains("Later edit.")));
    assert!(!before_recovery.blocks.iter().any(|block| block.text.contains("Model reply.")));
    assert!(before_recovery.fresh_public_replies.is_empty());
    let forced_recovery = forced_recovery.expect("force a fresh snapshot after a same-connection version reset");
    let tokenless_recovery = tokenless_recovery.expect("poll without a token after reset").expect("full snapshot");
    for snapshot in [forced_recovery, tokenless_recovery] {
        assert!(snapshot.blocks.iter().any(|block| block.text.contains("Recovered body.")));
        assert!(!snapshot.blocks.iter().any(|block| block.text.contains("Earlier body.")));
        assert!(snapshot.fresh_public_replies.is_empty());
    }

    // Check the wire budget only after the caller and recovery controls pass.
    assert_eq!(
        [
            ("explicit catalog: listContexts", after_catalog - before_catalog),
            ("seeded open ledger: listContexts", after_asks - after_catalog),
            ("baseline: subscribeContext", baseline_subscriptions),
            ("baseline: getBlocks", baseline_keyframes),
            ("two idle polls: getContextVersion", after_idle.0 - before_idle.0),
            ("two idle polls: getBlocks", after_idle.1 - before_idle.1),
            ("older row edit: getBlocks", after_change - after_idle.1),
            ("forced refresh: getBlocks", after_force - after_change),
            ("reconnect: getBlocks", after_resume - before_resume),
            ("running model: getBlocks", after_running - after_resume),
            ("running model reached readText", u64::from(running_text_reads > 0)),
            ("settlement: getBlocks", after_settlement - after_running),
            ("switch context: getBlocks", switch_keyframes),
        ],
        [
            ("explicit catalog: listContexts", 1),
            ("seeded open ledger: listContexts", 0),
            ("baseline: subscribeContext", 1),
            ("baseline: getBlocks", 1),
            ("two idle polls: getContextVersion", 2),
            ("two idle polls: getBlocks", 0),
            ("older row edit: getBlocks", 0),
            ("forced refresh: getBlocks", 1),
            ("reconnect: getBlocks", 1),
            ("running model: getBlocks", 0),
            ("running model reached readText", 1),
            ("settlement: getBlocks", 0),
            ("switch context: getBlocks", 1),
        ],
    );
}
