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
        for role in [KeyRole::Unknown, KeyRole::SpecializedMcp, KeyRole::User, KeyRole::Kaishd] {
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
        assert!(fixture.auth.set_key_role(&fixture.fingerprint, KeyRole::SpecializedMcp).unwrap());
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
        // One segment of 1,025 words. Send only its header and keep stdin open.
        channel.data_bytes([0u32.to_le_bytes(), 1025u32.to_le_bytes()].concat()).await.unwrap();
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
