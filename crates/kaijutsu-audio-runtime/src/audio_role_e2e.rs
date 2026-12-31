//! Linux loopback coverage for an audio-role rig. Hardware workers are not started.

mod clip;

use std::future::Future;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kaijutsu_audio::{CaptureEvent, MIDI_HISTORY_MIME, PCM_WAV_MIME, PcmFormat, PcmSampleFormat, PcmSamples};
use kaijutsu_cas::{ContentHash, ContentStore};
use kaijutsu_client::{ActorHandle, AudioActorHandle, AudioNodeInvocation, ConnectionStatus, HostKeyPolicy, KeySource, PeerConfig, SshClient, SshConfig, SshError};
use kaijutsu_client::rpc::KjExecutionResult;
use kaijutsu_kernel::kernel_db::{CharacterRow, KernelDb};
use kaijutsu_server::{AuthDb, KeyRole, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{ContextId, PrincipalId, Role, SSH_SFTP_SUBSYSTEM};
use russh::keys::{Algorithm, HashAlg, PrivateKey};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, LocalSet};
use tokio::time::{sleep, timeout};

use crate::CaptureControl;

const NODE: &str = "audio/fixture";
const INSTANCE: &str = "fixture-rig";
const MIDI: &str = "24:0";
const PCM: &str = "pcm:fixture";
const MIDI_MESSAGE: [u8; 3] = [0xb0, 1, 64];
const MIDI_SYSEX_PAYLOAD: usize = 12 * 1024;
const CAPTURE_CHUNK_BYTES: usize = 256 * 1024;
// One second of stereo f32 is larger than a capture transfer chunk.
const PCM_FORMAT: PcmFormat = PcmFormat { sample_rate: 48_000, channels: 2, sample_format: PcmSampleFormat::F32 };
const PCM_FRAME: [f32; 2] = [0.125, -0.25];
const SNAPSHOT_MIME: &str = "application/vnd.kaijutsu.audio-snapshot+json";

fn run_local<F, Fut>(test: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    kaijutsu_kernel::run_test_on_kaish_thread(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _entered = runtime.enter();
        runtime.block_on(LocalSet::new().run_until(async {
            timeout(Duration::from_secs(30), test()).await.expect("audio-role loopback scenario timed out");
        }));
    });
}

struct World {
    kernel: SharedKernel,
    audio_ssh: SshConfig,
    root_ssh: SshConfig,
    rig_principal: PrincipalId,
    listener_task: JoinHandle<()>,
}

struct Attached {
    actor: AudioActorHandle,
    requests: mpsc::Receiver<AudioNodeInvocation>,
}

impl World {
    async fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral(addr.port());
        let data = config.data_dir.clone().unwrap();
        let config = config.with_host_key_path(data.join("host-key"));
        let pin = config.key_source.load_or_generate().unwrap().public_key().fingerprint(HashAlg::Sha256).to_string();
        let audio_key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
        let rig_principal = PrincipalId::new();
        AuthDb::open(config.auth_db_path.as_ref().unwrap()).unwrap()
            .add_key_with_role(rig_principal, audio_key.public_key(), Some(NODE), KeyRole::Audio).unwrap();
        KernelDb::open(data.join("kernel.db")).unwrap().insert_character(&CharacterRow {
            principal_id: rig_principal,
            name: NODE.into(),
            rc_dir: None,
            console_ctx: None,
            mcp_hub_ctx: None,
            created_at: kaijutsu_types::now_millis() as i64,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root: false,
        }).unwrap();
        let ssh = |username: &str, key| SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: username.into(),
            key_source: KeySource::InMemory(key),
            host_key_policy: HostKeyPolicy::PinnedFingerprint(pin.clone()),
        };
        let root_ssh = ssh(SshServerConfig::EPHEMERAL_ROOT, config.root_key());
        let audio_ssh = ssh("fixture-rig", audio_key);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let listener_task = tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let kernel = rx.await.expect("ephemeral SSH server did not start");
        Self { kernel, audio_ssh, root_ssh, rig_principal, listener_task }
    }

    async fn attach(&self) -> Attached {
        let actor = kaijutsu_client::spawn_audio_actor(self.audio_ssh.clone(), INSTANCE.into());
        let _ = actor.whoami().await;
        connected(actor.watch_status()).await;
        assert_eq!(actor.whoami().await.unwrap().principal_id, self.rig_principal);
        let (requests_tx, requests) = mpsc::channel(32);
        let peer = actor.attach_audio_node(PeerConfig { nick: NODE.into(), instance: INSTANCE.into() }, requests_tx)
            .await.expect("attach the authenticated audio rig");
        assert_eq!(peer.nick, NODE);
        Attached { actor, requests }
    }

    async fn console(&self) -> (ActorHandle, ContextId) {
        let actor = kaijutsu_client::spawn_actor(self.root_ssh.clone(), None, "fixture-operator".into(), false);
        let _ = actor.whoami().await;
        connected(actor.watch_status()).await;
        let console = kaijutsu_client::choose_parent(None, &actor.list_contexts().await.unwrap()).unwrap().context_id;
        actor.join_context(console).await.expect("join fixture root console");
        (actor, console)
    }

    async fn root(&self) -> ActorHandle {
        let (actor, console) = self.console().await;
        // The console is private. Audio events use a normal conversation.
        let argv = kaijutsu_client::context_create_argv("audio-fixture", SshServerConfig::EPHEMERAL_PERFORMER, None);
        let reply = actor.execute_kj_quiet(console, argv).await.unwrap();
        let context = kaijutsu_client::context_id_from_create_result(&reply).expect("create cue context");
        actor.join_context(context).await.expect("join cue context");
        actor
    }

    async fn shutdown(self) {
        self.kernel.kernel.shutdown_runtime_worker().await.unwrap();
        self.listener_task.abort();
        assert!(self.listener_task.await.unwrap_err().is_cancelled());
    }
}

async fn connected(mut status: tokio::sync::watch::Receiver<ConnectionStatus>) {
    let status = status.wait_for(|state| matches!(state, ConnectionStatus::Connected { .. } | ConnectionStatus::Terminal { .. }))
        .await.expect("actor status channel closed before connecting");
    assert!(matches!(*status, ConnectionStatus::Connected { .. }), "actor not connected: {status:?}");
}

fn midi_sysex() -> Vec<u8> {
    // Noncommercial manufacturer ID; repeating 7-bit data makes the serialized take span chunks.
    let mut message = vec![0xf0, 0x7d];
    message.resize(2 + MIDI_SYSEX_PAYLOAD, 42);
    message.push(0xf7);
    message
}

struct FixtureHistories {
    midi: Arc<Mutex<crate::observer::Observation>>,
    pcm: Arc<Mutex<crate::pcm_history::PcmHistoryStore>>,
    base: Instant,
    base_epoch: u64,
    next_block: u64,
}

impl FixtureHistories {
    fn new() -> Self {
        let base = Instant::now() - Duration::from_secs(4);
        let base_epoch = kaijutsu_client::local_epoch_ns() - 4_000_000_000;
        let mut midi = crate::observer::Observation::new();
        midi.ports.push(crate::midi_in::ObservedPort {
            facts: crate::midi_match::PortFacts { client_name: "Fixture".into(), port_name: "Controls".into(), address: MIDI.into(), usb_id: None },
            readable: true, writable: false, listening: true, error: None,
        });
        midi.history.reconcile(&midi.ports, base).unwrap();
        midi.ready = true;
        let mut pcm = crate::pcm_history::PcmHistoryStore::default();
        pcm.watch_started(PCM, PCM_FORMAT, base).unwrap();
        Self { midi: Arc::new(Mutex::new(midi)), pcm: Arc::new(Mutex::new(pcm)), base, base_epoch, next_block: 0 }
    }

    fn advance(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.base);
        let end_block = elapsed.as_millis() as u64 / 50;
        let frames = PCM_FORMAT.sample_rate / 20;
        let samples = PCM_FRAME.repeat(frames as usize);
        let sysex = midi_sysex();
        let mut midi = self.midi.lock().unwrap();
        let mut pcm = self.pcm.lock().unwrap();
        for block in self.next_block..end_block {
            let at = self.base + Duration::from_millis(block * 50);
            let epoch_ns = self.base_epoch + block * 50_000_000;
            pcm.ingest_block(PCM, block * u64::from(frames), epoch_ns, at, PcmSamples::F32(samples.clone())).unwrap();
            if block.is_multiple_of(2) {
                for bytes in [MIDI_MESSAGE.to_vec(), sysex.clone()] {
                    midi.history.ingest(CaptureEvent { epoch_ns, source: MIDI.into(), bytes }, at).unwrap();
                }
            }
        }
        self.next_block = end_block;
        midi.head = Some((now, self.base_epoch + elapsed.as_nanos() as u64));
    }
}

struct CaptureTask {
    _actor: AudioActorHandle,
    task: JoinHandle<()>,
}

impl CaptureTask {
    fn start(attached: Attached) -> Self {
        let Attached { actor, mut requests } = attached;
        let clock = actor.clock_handle();
        let task = tokio::task::spawn_local(async move {
            let mut histories = FixtureHistories::new();
            let control = CaptureControl::with_fixture_histories(NODE, INSTANCE, clock, histories.midi.clone(), histories.pcm.clone());
            while let Some(request) = requests.recv().await {
                // Append fresh input to the same generations before inventory or a new take.
                if matches!(request.action.as_str(), "inventory" | "keep") {
                    histories.advance();
                }
                let result = control.handle(&request.action, &request.params).await;
                let _ = request.reply.send(result);
            }
        });
        Self { _actor: actor, task }
    }

    async fn shutdown(self) {
        self.task.abort();
        assert!(self.task.await.unwrap_err().is_cancelled());
    }
}

async fn kj(operator: &ActorHandle, context: ContextId, args: &[&str]) -> KjExecutionResult {
    operator.execute_kj_quiet(context, args.iter().map(|arg| (*arg).into()).collect()).await
        .unwrap_or_else(|error| panic!("kj {args:?}: {error}"))
}

fn data(reply: KjExecutionResult) -> Value {
    assert_eq!(reply.exit_code, 0, "kj refused: {}", reply.stderr);
    reply.data.expect("kj returned structured data")
}

async fn inventory(operator: &ActorHandle, context: ContextId) -> Value {
    let inventory = data(kj(operator, context, &["audio", "devices", "--node", NODE]).await);
    assert_eq!(inventory["node"], NODE);
    assert_eq!(inventory["instance"], INSTANCE);
    assert_eq!(inventory["sources"][0]["address"], MIDI);
    assert!(inventory["sources"][0]["retained_events"].as_u64().unwrap() > 0);
    assert_eq!(inventory["pcm"]["sources"][0]["address"], PCM);
    assert!(inventory["pcm"]["sources"][0]["retained_frames"].as_u64().unwrap() > 0);
    inventory
}

#[test]
#[ignore = "Linux loopback SSH with an ephemeral kernel and synthetic retained media"]
fn audio_role_registers_without_broad_sftp() {
    run_local(|| async {
        let world = World::start().await;
        let capture = CaptureTask::start(world.attach().await);
        let (operator, console) = world.console().await;
        inventory(&operator, console).await;

        let mut rig = SshClient::new(world.audio_ssh.clone());
        let broad_sftp = rig.connect_subsystem(SSH_SFTP_SUBSYSTEM).await.map(drop);
        assert!(matches!(&broad_sftp, Err(SshError::SubsystemRefused { subsystem }) if subsystem == SSH_SFTP_SUBSYSTEM),
            "the live audio-role key must still be refused broad SFTP: {broad_sftp:?}");
        let mut user = SshClient::new(world.root_ssh.clone());
        let channel = user.connect_subsystem(SSH_SFTP_SUBSYSTEM).await.expect("the same server admits user-role SFTP");
        drop((channel, user, rig, operator));
        capture.shutdown().await;
        world.shutdown().await;
    });
}

fn cas_bytes(world: &World, hash: &Value, mime: &str) -> Vec<u8> {
    let hash = ContentHash::from_str_checked(hash.as_str().expect("published CAS hash")).unwrap();
    let cas = world.kernel.kernel.cas();
    let reference = cas.inspect(&hash).unwrap().expect("published CAS metadata");
    assert_eq!(reference.mime_type, mime);
    let bytes = cas.retrieve(&hash).unwrap().expect("published CAS bytes");
    assert_eq!(ContentHash::from_data(&bytes), hash);
    assert_eq!(reference.size_bytes, bytes.len() as u64);
    bytes
}

fn check_artifact(world: &World, source: &str, generation: &Value, entry: &Value) {
    let mime = if source == PCM { PCM_WAV_MIME } else { MIDI_HISTORY_MIME };
    assert_eq!(entry["mime"], mime);
    let bytes = cas_bytes(world, &entry["hash"], mime);
    assert_eq!(entry["bytes"], bytes.len() as u64);
    assert!(bytes.len() > CAPTURE_CHUNK_BYTES, "{source} must exercise more than one transfer chunk");
    if source == PCM {
        let wav = kaijutsu_audio::parse_pcm_wav(&bytes).unwrap();
        assert_eq!(wav.format, PCM_FORMAT);
        assert!(wav.frames.abs_diff(u64::from(PCM_FORMAT.sample_rate)) <= 1, "one second of PCM, got {} frames", wav.frames);
        let frame_bytes: Vec<u8> = PCM_FRAME.into_iter().flat_map(f32::to_le_bytes).collect();
        assert_eq!(wav.data.len(), wav.frames as usize * frame_bytes.len());
        assert!(wav.data.chunks_exact(frame_bytes.len()).all(|frame| frame == frame_bytes.as_slice()));
        let manifest: Value = serde_json::from_slice(&wav.manifest.unwrap()).unwrap();
        assert_eq!(manifest["node"], NODE);
        assert_eq!(manifest["source"], source);
        assert_eq!(&manifest["generation"], generation);
        assert_eq!(manifest["frames"], wav.frames);
    } else {
        let artifact: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(artifact["kind"], "midi-history");
        assert_eq!(artifact["node"], NODE);
        assert_eq!(artifact["window"]["source"], source);
        assert_eq!(&artifact["window"]["generation"], generation);
        let events = artifact["window"]["events"].as_array().unwrap();
        let control = json!(MIDI_MESSAGE);
        let sysex = json!(midi_sysex());
        let mut control_count = 0;
        let mut sysex_count = 0;
        for event in events {
            assert_eq!(event["source"], source);
            if event["bytes"] == control {
                control_count += 1;
            } else {
                assert!(event["bytes"] == sysex, "published SysEx did not match the fixture bytes");
                sysex_count += 1;
            }
        }
        assert!(control_count > 0, "the take must contain retained control events");
        assert_eq!(control_count, sysex_count, "coincident control and SysEx events must both survive");
    }
}

async fn keep_status(operator: &ActorHandle, console: ContextId, source: &str, id: &str) -> Value {
    let mut last = None;
    let result = timeout(Duration::from_secs(8), async {
        loop {
            let status = data(kj(operator, console, &["audio", "keep-status", id]).await);
            match status["state"].as_str() {
                Some("complete" | "cancelled") => return status,
                Some("failed") if status["error"].is_string() => return status,
                _ => {
                    last = Some(status);
                    sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }).await;
    result.unwrap_or_else(|_| panic!("{source} keep {id} did not settle; last status: {last:?}"))
}

#[test]
#[ignore = "Linux loopback SSH with an ephemeral kernel and synthetic retained media"]
fn retained_midi_and_pcm_keep_over_audio_role() {
    run_local(|| async {
        let world = World::start().await;
        let (operator, console) = world.console().await;
        let capture = CaptureTask::start(world.attach().await);
        let inventory = inventory(&operator, console).await;
        let mut jobs = Vec::new();
        for (source, generation) in [(MIDI, &inventory["sources"][0]["generation"]), (PCM, &inventory["pcm"]["sources"][0]["generation"])] {
            let started = data(kj(&operator, console, &["audio", "keep", "--node", NODE, "--source", source,
                "--generation", generation.as_str().unwrap(), "--seconds", "1"]).await);
            jobs.push((source, generation, started["id"].as_str().expect("accepted job ID").to_string()));
        }
        let mut failures = Vec::new();
        for (source, generation, id) in jobs {
            let status = keep_status(&operator, console, source, &id).await;
            if status["state"] == "complete" {
                assert_eq!(status["protection"], "kernel-cas", "{source} keep {id}: {status}");
                check_artifact(&world, source, generation, &status);
            } else {
                failures.push(format!("{source} keep {id}: {status}"));
            }
        }
        drop(operator);
        capture.shutdown().await;
        world.shutdown().await;
        assert!(failures.is_empty(), "accepted audio-role takes must publish and release: {}", failures.join("; "));
    });
}

#[test]
#[ignore = "Linux loopback SSH with an ephemeral kernel and synthetic retained media"]
fn retained_media_snapshot_over_audio_role() {
    run_local(|| async {
        let world = World::start().await;
        let (operator, console) = world.console().await;
        let capture = CaptureTask::start(world.attach().await);
        let inventory = inventory(&operator, console).await;
        let asset_count = || world.kernel.documents.block_snapshots(console).unwrap().into_iter().filter(|b| b.role == Role::Asset).count();
        let before_assets = asset_count();
        let before_cas = world.kernel.kernel.cas().list_objects().unwrap();
        let reply = kj(&operator, console, &["audio", "snapshot", "--node", NODE, "--last", "1s", "--ago", "1s"]).await;
        let failure = if reply.exit_code != 0 {
            Some(format!("exit {}: {}{}; asset count {} -> {}; CAS unchanged: {}",
                reply.exit_code, reply.stdout, reply.stderr, before_assets, asset_count(),
                world.kernel.kernel.cas().list_objects().unwrap() == before_cas))
        } else {
            let result = data(reply);
            let manifest: Value = serde_json::from_slice(&cas_bytes(&world, &result["manifest"], SNAPSHOT_MIME)).unwrap();
            assert_eq!(manifest["kind"], "audio-snapshot");
            assert_eq!(manifest["parts"], result["parts"]);
            assert!(manifest["pending"] == json!([]) && manifest["skipped"] == json!([]),
                "all selected parts must publish; pending: {}; skipped: {}", manifest["pending"], manifest["skipped"]);
            let parts = manifest["parts"].as_array().unwrap();
            assert_eq!(parts.len(), 2);
            for (source, generation) in [(MIDI, &inventory["sources"][0]["generation"]), (PCM, &inventory["pcm"]["sources"][0]["generation"])] {
                let part = parts.iter().find(|part| part["source"] == source).expect("part for retained source");
                assert_eq!(part["node"], NODE);
                assert_eq!(&part["generation"], generation);
                assert_eq!(part["start_epoch_ns"], manifest["start_epoch_ns"]);
                assert_eq!(part["end_epoch_ns"], manifest["end_epoch_ns"]);
                check_artifact(&world, source, generation, part);
            }
            let pointer = world.kernel.documents.block_snapshots(console).unwrap().into_iter()
                .find(|block| Some(block.id.to_key().as_str()) == result["block"].as_str()).expect("snapshot pointer in caller's context");
            assert_eq!(pointer.role, Role::Asset);
            assert!(pointer.content.contains(result["manifest"].as_str().unwrap()));
            assert_eq!(asset_count(), before_assets + 1);
            None
        };
        drop(operator);
        capture.shutdown().await;
        world.shutdown().await;
        assert!(failure.is_none(), "audio-role snapshot must publish both parts: {failure:?}");
    });
}
