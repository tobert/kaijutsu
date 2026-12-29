use super::{Rehearsal, Scene};
use crate::{AuthDb, KeyRole, SshServer, SshServerConfig};
use capnp_rpc::{RpcSystem, rpc_twoparty_capnp::Side, twoparty};
use futures::AsyncReadExt;
use kaijutsu_client::{HostKeyPolicy, KeySource, SshClient, SshConfig};
use kaijutsu_kernel::kernel_db::KernelDb;
use kaijutsu_types::{PrincipalId, SSH_XR_SUBSYSTEM, XR_WIRE_VERSION};
use kaijutsu_wire::{xr_capnp::{headset, xr_host}, xr_reader_options};
use russh::ChannelMsg;
use russh::keys::{Algorithm, PrivateKey};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::compat::TokioAsyncReadCompatExt;

const WAIT: Duration = Duration::from_secs(10);

fn run_local<F: Future<Output = ()>>(test: impl FnOnce() -> F + Send + 'static) {
    kaijutsu_kernel::run_test_on_kaish_thread(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _entered = rt.enter();
        tokio::task::LocalSet::new().block_on(&rt, timeout(Duration::from_secs(45), test()))
            .expect("XR loopback test timed out");
    });
}

struct Fixture {
    headset: SshConfig,
    principal: PrincipalId,
    fingerprint: String,
    auth: AuthDb,
    report: oneshot::Receiver<Scene>,
}

impl Fixture {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral(addr.port());
        let principal = KernelDb::open(config.data_dir.as_ref().unwrap().join("kernel.db"))
            .unwrap().get_character_by_name(SshServerConfig::EPHEMERAL_PERFORMER)
            .unwrap().unwrap().principal_id;
        let auth = AuthDb::open(config.auth_db_path.as_ref().unwrap()).unwrap();
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let fingerprint = auth.add_key(principal, key.public_key(), None).unwrap();
        let (rehearsal, report) = Rehearsal::new(principal, fingerprint.clone());
        let (ready, started) = oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config)
                .run_on_listener_inner(listener, Some(ready), Some(Arc::new(rehearsal)))
                .await.unwrap();
        });
        timeout(WAIT, started).await.unwrap().unwrap();
        let headset = SshConfig {
            host: addr.ip().to_string(), port: addr.port(), username: "fixture".into(),
            key_source: KeySource::InMemory(Arc::new(key)),
            host_key_policy: HostKeyPolicy::AcceptAny,
        };
        Self { headset, principal, fingerprint, auth, report }
    }

    async fn open(&self) -> (SshClient, russh::Channel<russh::client::Msg>) {
        let mut ssh = SshClient::new(self.headset.clone());
        let mut channel = ssh.connect_subsystem(SSH_XR_SUBSYSTEM).await.unwrap();
        let decision = timeout(WAIT, channel.wait()).await.unwrap();
        assert!(matches!(decision, Some(ChannelMsg::Success)), "XR admission: {decision:?}");
        (ssh, channel)
    }

    async fn connect(&self) -> Connection {
        let (ssh, channel) = self.open().await;
        let (reader, writer) = channel.into_stream().compat().split();
        let network = twoparty::VatNetwork::new(reader, writer, Side::Client, xr_reader_options());
        let mut rpc = RpcSystem::new(Box::new(network), None);
        let host = rpc.bootstrap(Side::Server);
        tokio::task::spawn_local(rpc);
        Connection { _ssh: ssh, host, inspections: Rc::default() }
    }
}

struct Connection {
    _ssh: SshClient,
    host: xr_host::Client,
    inspections: Rc<Cell<u32>>,
}

impl Connection {
    async fn probe(&self, version: u32, distance: impl Fn() -> Option<u8> + 'static) -> capnp::Result<u32> {
        let mut request = self.host.probe_request();
        request.get().set_wire_version(version);
        request.get().set_headset(capnp_rpc::new_client(Display {
            calls: self.inspections.clone(), distance: Box::new(distance),
        }));
        let response = timeout(WAIT, request.send().promise).await.expect("probe timed out")?;
        Ok(response.get()?.get_wire_version())
    }
}

struct Display {
    calls: Rc<Cell<u32>>,
    distance: Box<dyn Fn() -> Option<u8>>,
}

impl headset::Server for Display {
    async fn inspect(
        self: Rc<Self>,
        params: headset::InspectParams,
        mut results: headset::InspectResults,
    ) -> capnp::Result<()> {
        self.calls.set(self.calls.get() + 1);
        assert_eq!(params.get()?.get_wire_version(), XR_WIRE_VERSION);
        let Some(distance) = (self.distance)() else { return std::future::pending().await; };
        let mut scene = results.get().init_scene();
        scene.set_calm(true);
        scene.set_distance_step(distance);
        Ok(())
    }

    async fn apply_command(
        self: Rc<Self>,
        params: headset::ApplyCommandParams,
        mut results: headset::ApplyCommandResults,
    ) -> capnp::Result<()> {
        let p = params.get()?;
        if p.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!("expected XR wire version {XR_WIRE_VERSION}")));
        }
        let mut out = results.get().init_outcome();
        out.set_kind(kaijutsu_wire::xr_capnp::XrCommandOutcomeKind::HeldLocal);
        Ok(())
    }
}

async fn refused(config: SshConfig) {
    let mut ssh = SshClient::new(config);
    let mut channel = ssh.connect_subsystem(SSH_XR_SUBSYSTEM).await.unwrap();
    assert_refusal(&mut channel).await;
}

async fn assert_refusal(channel: &mut russh::Channel<russh::client::Msg>) {
    let decision = timeout(WAIT, channel.wait()).await.unwrap();
    assert!(matches!(decision, Some(ChannelMsg::Failure)), "XR admission: {decision:?}");
    let close = timeout(WAIT, channel.wait()).await.unwrap();
    assert!(matches!(close, Some(ChannelMsg::Close) | None), "XR not closed: {close:?}");
}

#[test]
fn explicit_fixture_opens_xr() {
    run_local(|| async {
        let fixture = Fixture::start().await;
        let connection = fixture.connect().await;
        assert_eq!(connection.probe(XR_WIRE_VERSION, || Some(5)).await.unwrap(), XR_WIRE_VERSION);
        assert_eq!(timeout(WAIT, fixture.report).await.unwrap().unwrap(), Scene {
            calm: true, distance_step: 5,
        });
        assert!(connection.probe(XR_WIRE_VERSION, || Some(9)).await.is_err());
        assert_eq!(connection.inspections.get(), 1);
        refused(fixture.headset).await;
    });
}

#[test]
fn no_existing_role_or_sibling_key_can_claim_the_fixture() {
    run_local(|| async {
        let fixture = Fixture::start().await;
        // Unenrolled Device, sibling Unknown, Agent, Audio, Video, Kaishd are all refused on kaijutsu-xr.
        for role in [
            KeyRole::Unknown,
            KeyRole::Device,
            KeyRole::Agent,
            KeyRole::Audio,
            KeyRole::Video,
            KeyRole::Kaishd,
        ] {
            let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            fixture.auth.add_key_with_role(fixture.principal, key.public_key(), Some("headset"), role).unwrap();
            refused(SshConfig {
                key_source: KeySource::InMemory(Arc::new(key)), username: "headset".into(),
                ..fixture.headset.clone()
            }).await;
        }
        let mut unknown = SshClient::new(SshConfig {
            key_source: KeySource::ephemeral(), ..fixture.headset.clone()
        });
        assert!(matches!(
            unknown.connect_subsystem(SSH_XR_SUBSYSTEM).await,
            Err(kaijutsu_client::SshError::AuthFailed(_))
        ));
        let connection = fixture.connect().await;
        assert!(fixture.auth.remove_key(&fixture.fingerprint).unwrap());
        assert!(connection.probe(XR_WIRE_VERSION, || Some(1)).await.is_err());
        assert_eq!(connection.inspections.get(), 0, "revoked before inspect");
        assert!(timeout(WAIT, fixture.report).await.unwrap().is_err());
    });
}

#[test]
fn a_reclassified_or_rebound_key_cannot_open_xr() {
    run_local(|| async {
        let fixture = Fixture::start().await;
        assert!(fixture.auth.set_key_role(&fixture.fingerprint, KeyRole::Agent).unwrap());
        refused(fixture.headset.clone()).await;
        let KeySource::InMemory(key) = &fixture.headset.key_source else { unreachable!() };
        fixture.auth.rebind_key(PrincipalId::new(), key.public_key(), None).unwrap();
        refused(fixture.headset).await;
    });
}

#[test]
fn binding_is_rechecked_between_authentication_and_subsystem_request() {
    // SshClient requests the subsystem immediately. Pause at the underlying
    // SSH channel boundary to change the disposable binding in between.
    struct Loopback;
    impl russh::client::Handler for Loopback {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self, _: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    run_local(|| async {
        let fixture = Fixture::start().await;
        let endpoint = ("127.0.0.1", fixture.headset.port);
        let mut session = russh::client::connect(Arc::default(), endpoint, Loopback).await.unwrap();
        let KeySource::InMemory(key) = &fixture.headset.key_source else { unreachable!() };
        let identity = russh::keys::PrivateKeyWithHashAlg::new(key.clone(), None);
        assert!(session.authenticate_publickey("fixture", identity).await.unwrap().success());
        let mut channel = session.channel_open_session().await.unwrap();
        assert!(fixture.auth.remove_key(&fixture.fingerprint).unwrap());
        channel.request_subsystem(true, SSH_XR_SUBSYSTEM).await.unwrap();
        assert_refusal(&mut channel).await;
    });
}

#[test]
fn revoke_during_inspection_discards_the_reply() {
    run_local(|| async {
        let fixture = Fixture::start().await;
        let connection = fixture.connect().await;
        let error = connection.probe(XR_WIRE_VERSION, move || {
            assert!(fixture.auth.remove_key(&fixture.fingerprint).unwrap());
            Some(5)
        }).await.unwrap_err();
        assert!(error.to_string().contains("binding changed"), "{error}");
        assert_eq!(connection.inspections.get(), 1);
        assert!(timeout(WAIT, fixture.report).await.unwrap().is_err());
    });
}

#[test]
fn idle_channel_expires_without_a_report() {
    run_local(|| async {
        let fixture = Fixture::start().await;
        let (_ssh, channel) = fixture.open().await;
        // The RPC disconnector can send an abort before closing the SSH channel.
        timeout(WAIT, tokio::io::copy(&mut channel.into_stream(), &mut tokio::io::sink()))
            .await.expect("idle XR channel still open").unwrap();
        assert!(timeout(WAIT, fixture.report).await.unwrap().is_err());
    });
}

#[test]
fn oversized_message_is_refused_before_reading_its_body() {
    run_local(|| async {
        let fixture = Fixture::start().await;
        let (_ssh, channel) = fixture.open().await;
        // One segment of 2,049 words (above xr_reader_options' 2,048-word / 16 KiB limit).
        channel.data_bytes([0u32.to_le_bytes(), 2049u32.to_le_bytes()].concat()).await.unwrap();
        timeout(Duration::from_secs(3), tokio::io::copy(&mut channel.into_stream(), &mut tokio::io::sink()))
            .await.expect("XR reader waited for the body").unwrap();
        assert!(timeout(WAIT, fixture.report).await.unwrap().is_err());
    });
}

#[test]
fn incompatible_versions_fail_before_inspection() {
    run_local(|| async {
        for version in [0, XR_WIRE_VERSION + 1] {
            let fixture = Fixture::start().await;
            let connection = fixture.connect().await;
            let error = connection.probe(version, || Some(1)).await.unwrap_err();
            assert!(error.to_string().contains("version"), "{error}");
            assert!(connection.probe(XR_WIRE_VERSION, || Some(1)).await.is_err());
            assert_eq!(connection.inspections.get(), 0);
            assert!(timeout(WAIT, fixture.report).await.unwrap().is_err());
        }
    });
}

#[test]
fn no_snapshot_for_out_of_range_or_unresponsive_display() {
    run_local(|| async {
        for distance in [Some(0), Some(10), None] {
            let fixture = Fixture::start().await;
            let connection = fixture.connect().await;
            let error = connection.probe(XR_WIRE_VERSION, move || distance).await.unwrap_err();
            let reason = if distance.is_some() { "distance step" } else { "timed out" };
            assert!(error.to_string().contains(reason), "{error}");
            assert_eq!(connection.inspections.get(), 1);
            assert!(timeout(WAIT, fixture.report).await.unwrap().is_err());
        }
    });
}

struct LiveHeadsetMock {
    seen: Rc<std::cell::RefCell<Vec<kaijutsu_types::XrCommand>>>,
    next_outcome: Rc<std::cell::RefCell<kaijutsu_types::XrCommandReply>>,
}

impl headset::Server for LiveHeadsetMock {
    async fn inspect(
        self: Rc<Self>,
        params: headset::InspectParams,
        mut results: headset::InspectResults,
    ) -> capnp::Result<()> {
        if params.get()?.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!(
                "expected XR wire version {XR_WIRE_VERSION}"
            )));
        }
        kaijutsu_wire::set_xr_scene_state(
            results.get().init_scene(),
            &kaijutsu_types::XrSceneState::default(),
        );
        Ok(())
    }

    async fn apply_command(
        self: Rc<Self>,
        params: headset::ApplyCommandParams,
        mut results: headset::ApplyCommandResults,
    ) -> capnp::Result<()> {
        let p = params.get()?;
        if p.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!(
                "expected XR wire version {XR_WIRE_VERSION}"
            )));
        }
        let cmd = kaijutsu_wire::parse_xr_command(p.get_command()?)?;
        self.seen.borrow_mut().push(cmd);
        let reply = self.next_outcome.borrow().clone();
        kaijutsu_wire::set_xr_command_reply(results.get().init_outcome(), &reply);
        Ok(())
    }
}

#[test]
fn production_xr_admits_enrolled_device_and_user_delivers_kj_xr_and_refuses_others() {
    use kaijutsu_types::{BlockFilter, BlockKind, XrCommand, XrCommandReply, XrSceneState};

    run_local(|| async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral(addr.port());
        let root_key = config.root_key();
        let auth = AuthDb::open(config.auth_db_path.as_ref().unwrap()).unwrap();
        let db = KernelDb::open(config.data_dir.as_ref().unwrap().join("kernel.db")).unwrap();
        let root_principal = db
            .get_character_by_name(SshServerConfig::EPHEMERAL_ROOT)
            .unwrap()
            .unwrap()
            .principal_id;
        let performer_principal = db
            .get_character_by_name(SshServerConfig::EPHEMERAL_PERFORMER)
            .unwrap()
            .unwrap()
            .principal_id;

        // Enrolled Device key (belongs to performer, enrolled to root).
        let enrolled_device_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let enrolled_fp = auth
            .add_key_with_role(
                performer_principal,
                enrolled_device_key.public_key(),
                Some("bsb2"),
                KeyRole::Device,
            )
            .unwrap();
        auth.enroll_agent_key(&enrolled_fp, root_principal).unwrap();

        // Refused keys: unenrolled Device, Agent, Audio.
        let unenrolled_device_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        auth.add_key_with_role(
            performer_principal,
            unenrolled_device_key.public_key(),
            Some("rogue-device"),
            KeyRole::Device,
        )
        .unwrap();
        let agent_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let agent_fp = auth
            .add_key_with_role(
                performer_principal,
                agent_key.public_key(),
                Some("agent"),
                KeyRole::Agent,
            )
            .unwrap();
        auth.enroll_agent_key(&agent_fp, root_principal).unwrap();
        let audio_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        auth.add_key_with_role(
            performer_principal,
            audio_key.public_key(),
            Some("audio"),
            KeyRole::Audio,
        )
        .unwrap();
        drop(db);

        let (kernel_tx, kernel_rx) = oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config)
                .run_on_listener_with_kernel_sink(listener, kernel_tx)
                .await
                .unwrap();
        });
        let shared = timeout(WAIT, kernel_rx).await.unwrap().unwrap();

        let make_cfg = |name: &str, key: Arc<PrivateKey>| SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: name.into(),
            key_source: KeySource::InMemory(key),
            host_key_policy: HostKeyPolicy::AcceptAny,
        };

        // Unenrolled Device, Agent (even enrolled), and Audio are all refused.
        for (label, key) in [
            ("unenrolled-device", Arc::new(unenrolled_device_key)),
            ("agent", Arc::new(agent_key)),
            ("audio", Arc::new(audio_key)),
        ] {
            refused(make_cfg(label, key)).await;
        }

        // Create a readable context via root so kj xr and reportChoiceSelected have a live context.
        let root_client = kaijutsu_client::connect_ssh(make_cfg("root", root_key.clone()))
            .await
            .unwrap();
        let (root_handle, _) = root_client.bind_kernel().await.unwrap();
        let roots = root_handle.list_contexts().await.unwrap();
        let root_ctx = kaijutsu_client::choose_parent(None, &roots)
            .unwrap()
            .context_id;

        // Without any headset attached, `kj xr calm` must fail honestly.
        let no_headset = root_handle
            .execute_kj_quiet(root_ctx, &["xr".into(), "calm".into()])
            .await
            .unwrap();
        assert_ne!(no_headset.exit_code, 0, "expected error with no headset: {no_headset:?}");
        assert!(
            no_headset.stderr.contains("no authorized headset is attached")
                || no_headset.stdout.contains("no authorized headset is attached"),
            "{no_headset:?}"
        );

        // Enrolled Device connects to production kaijutsu-xr and calls attachHeadset.
        let mut device_ssh = SshClient::new(make_cfg("bsb2", Arc::new(enrolled_device_key)));
        let mut chan = device_ssh.connect_subsystem(SSH_XR_SUBSYSTEM).await.unwrap();
        assert!(matches!(timeout(WAIT, chan.wait()).await.unwrap(), Some(ChannelMsg::Success)));
        let (reader, writer) = chan.into_stream().compat().split();
        let network = twoparty::VatNetwork::new(reader, writer, Side::Client, xr_reader_options());
        let mut rpc = RpcSystem::new(Box::new(network), None);
        let host: xr_host::Client = rpc.bootstrap(Side::Server);
        let rpc_task = tokio::task::spawn_local(rpc);

        let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
        let next_outcome = Rc::new(std::cell::RefCell::new(XrCommandReply::applied(Some(
            XrSceneState::default(),
        ))));
        let mut attach_req = host.attach_headset_request();
        {
            let mut p = attach_req.get();
            p.set_wire_version(XR_WIRE_VERSION);
            p.set_instance("bsb2-unit");
            p.set_headset(capnp_rpc::new_client(LiveHeadsetMock {
                seen: seen.clone(),
                next_outcome: next_outcome.clone(),
            }));
        }
        let attach_resp = timeout(WAIT, attach_req.send().promise)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attach_resp.get().unwrap().get_wire_version(), XR_WIRE_VERSION);
        let xr_session = attach_resp.get().unwrap().get_session().unwrap();
        assert_eq!(shared.kernel.xr_registry().read().count(), 1);

        // 1. Applied outcome
        let applied = root_handle
            .execute_kj_quiet(
                root_ctx,
                &[
                    "xr".into(),
                    "whisper".into(),
                    "--target".into(),
                    "astra".into(),
                    "bar".into(),
                    "8".into(),
                ],
            )
            .await
            .unwrap();
        assert_eq!(applied.exit_code, 0, "applied failed: {applied:?}");
        assert!(applied.stdout.contains("applied"), "{applied:?}");

        // 2. GatedLocal outcome
        *next_outcome.borrow_mut() = XrCommandReply::gated_local("2 s AgentGate", None);
        let gated = root_handle
            .execute_kj_quiet(root_ctx, &["xr".into(), "dist".into(), "7".into()])
            .await
            .unwrap();
        assert_eq!(gated.exit_code, 0, "gated failed: {gated:?}");
        assert!(gated.stdout.contains("gated_local"), "{gated:?}");

        // 3. HeldLocal outcome
        *next_outcome.borrow_mut() = XrCommandReply::held_local("B/Esc calm hold", None);
        let held = root_handle
            .execute_kj_quiet(root_ctx, &["xr".into(), "resume".into()])
            .await
            .unwrap();
        assert_eq!(held.exit_code, 0, "held failed: {held:?}");
        assert!(held.stdout.contains("held_local"), "{held:?}");

        assert_eq!(
            seen.borrow().as_slice(),
            &[
                XrCommand::Whisper {
                    target: "astra".into(),
                    text: "bar 8".into(),
                },
                XrCommand::Dist { step: 7 },
                XrCommand::Resume,
            ]
        );

        // Drop device session -> RAII guard unregisters headset cleanly.
        drop(xr_session);
        drop(host);
        rpc_task.abort();
        drop(device_ssh);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while shared.kernel.xr_registry().read().count() > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            shared.kernel.xr_registry().read().count(),
            0,
            "disconnect must unregister headset via RAII guard"
        );

        // KeyRole::User also connects to production kaijutsu-xr and records choice selection.
        let mut user_ssh = SshClient::new(make_cfg("root", root_key));
        let mut user_chan = user_ssh.connect_subsystem(SSH_XR_SUBSYSTEM).await.unwrap();
        assert!(matches!(
            timeout(WAIT, user_chan.wait()).await.unwrap(),
            Some(ChannelMsg::Success)
        ));
        let (r, w) = user_chan.into_stream().compat().split();
        let net = twoparty::VatNetwork::new(r, w, Side::Client, xr_reader_options());
        let mut user_rpc = RpcSystem::new(Box::new(net), None);
        let user_host: xr_host::Client = user_rpc.bootstrap(Side::Server);
        let user_rpc_task = tokio::task::spawn_local(user_rpc);

        let mut req = user_host.attach_headset_request();
        {
            let mut p = req.get();
            p.set_wire_version(XR_WIRE_VERSION);
            p.set_instance("user-headset");
            p.set_headset(capnp_rpc::new_client(LiveHeadsetMock {
                seen: Rc::new(std::cell::RefCell::new(Vec::new())),
                next_outcome: Rc::new(std::cell::RefCell::new(XrCommandReply::applied(None))),
            }));
        }
        let user_session = timeout(WAIT, req.send().promise)
            .await
            .unwrap()
            .unwrap()
            .get()
            .unwrap()
            .get_session()
            .unwrap();

        // A second attachHeadset while the first is live on the same channel is refused.
        let mut second_attach = user_host.attach_headset_request();
        {
            let mut p = second_attach.get();
            p.set_wire_version(XR_WIRE_VERSION);
            p.set_instance("second-headset");
            p.set_headset(capnp_rpc::new_client(LiveHeadsetMock {
                seen: Rc::new(std::cell::RefCell::new(Vec::new())),
                next_outcome: Rc::new(std::cell::RefCell::new(XrCommandReply::applied(None))),
            }));
        }
        assert!(
            timeout(WAIT, second_attach.send().promise)
                .await
                .unwrap()
                .is_err(),
            "second active attachHeadset on same channel must be refused"
        );

        // Forged cueId that was never issued on this attachment is refused.
        let mut forged = user_session.report_choice_selected_request();
        forged.get().set_cue_id("forged-cue");
        forged.get().set_option_index(0);
        forged.get().set_option_label("Build");
        assert!(
            timeout(WAIT, forged.send().promise).await.unwrap().is_err(),
            "forged choice cue must be refused"
        );

        // Issue a real `kj xr choices` command so the attachment tracks its cueId + options.
        let issued = root_handle
            .execute_kj_quiet(
                root_ctx,
                &[
                    "xr".into(),
                    "choices".into(),
                    "--target".into(),
                    "astra".into(),
                    "--prompt".into(),
                    "Next?".into(),
                    "--option".into(),
                    "Stay".into(),
                    "--option".into(),
                    "Build".into(),
                ],
            )
            .await
            .unwrap();
        assert_eq!(issued.exit_code, 0, "choices failed: {issued:?}");
        let cue_id = issued
            .stdout
            .split('(')
            .nth(1)
            .and_then(|s| s.split(')').next())
            .expect("stdout includes cue_id in parens")
            .to_string();

        // Mismatched label and out-of-range index are refused without consuming the cue.
        let mut wrong_label = user_session.report_choice_selected_request();
        wrong_label.get().set_cue_id(&cue_id);
        wrong_label.get().set_option_index(1);
        wrong_label.get().set_option_label("Wrong");
        assert!(timeout(WAIT, wrong_label.send().promise).await.unwrap().is_err());

        let mut bad_index = user_session.report_choice_selected_request();
        bad_index.get().set_cue_id(&cue_id);
        bad_index.get().set_option_index(9);
        bad_index.get().set_option_label("Build");
        assert!(timeout(WAIT, bad_index.send().promise).await.unwrap().is_err());

        // Matching issued cue + index + label succeeds and records Notification in source ctx.
        let mut choice = user_session.report_choice_selected_request();
        choice.get().set_cue_id(&cue_id);
        choice.get().set_option_index(1);
        choice.get().set_option_label("Build");
        timeout(WAIT, choice.send().promise).await.unwrap().unwrap();

        // Replaying the consumed cue is refused.
        let mut replay = user_session.report_choice_selected_request();
        replay.get().set_cue_id(&cue_id);
        replay.get().set_option_index(1);
        replay.get().set_option_label("Build");
        assert!(
            timeout(WAIT, replay.send().promise).await.unwrap().is_err(),
            "replayed XR choice cue must be refused"
        );

        let blocks = shared
            .documents
            .query_blocks(root_ctx, &BlockFilter::default())
            .unwrap();
        assert!(
            blocks.iter().any(|b| b.kind == BlockKind::Notification
                && b.content.contains(&cue_id)
                && b.content.contains("Build")),
            "expected connection-stamped Notification block for XR choice: {blocks:?}"
        );

        user_rpc_task.abort();
    });
}
