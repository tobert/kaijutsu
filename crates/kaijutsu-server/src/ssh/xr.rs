//! One read-only snapshot per disposable XR fixture. No current SSH role
//! establishes a headset binding; only the loopback tests create this grant.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use capnp_rpc::{RpcSystem, rpc_twoparty_capnp::Side, twoparty};
use futures::AsyncReadExt;
use kaijutsu_types::{PrincipalId, XR_WIRE_VERSION};
use kaijutsu_wire::{xr_capnp::xr_host, xr_reader_options};
use parking_lot::Mutex;
use russh::{Channel, server::Msg};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::compat::TokioAsyncReadCompatExt;

use super::{AuthDb, KeyRole, binding_is_current};

const CHANNEL_LIMIT: Duration = Duration::from_secs(5);
const INSPECT_LIMIT: Duration = Duration::from_secs(2);

type Incoming = (Channel<Msg>, Arc<Mutex<AuthDb>>);

pub(super) struct Rehearsal {
    principal: PrincipalId,
    fingerprint: String,
    incoming: Mutex<Option<oneshot::Sender<Incoming>>>,
}

impl Rehearsal {
    fn new(principal: PrincipalId, fingerprint: String) -> (Self, oneshot::Receiver<Scene>) {
        // The SSH handler is Send, the RPC system is not. Hand just one
        // verified channel to the fixture's LocalSet, even across reconnects.
        let (incoming, channel) = oneshot::channel::<Incoming>();
        let (report, observed) = oneshot::channel();
        let fixture = Self {
            principal, fingerprint: fingerprint.clone(), incoming: Mutex::new(Some(incoming)),
        };
        tokio::task::spawn_local(async move {
            if let Ok((channel, auth)) = channel.await {
                Host { principal, fingerprint, auth, report: Cell::new(Some(report)) }
                    .serve(channel).await;
            }
        });
        (fixture, observed)
    }

    pub(super) fn matches(&self, principal: PrincipalId, role: KeyRole, fingerprint: &str) -> bool {
        role == KeyRole::Unknown && principal == self.principal && fingerprint == self.fingerprint
    }

    pub(super) fn accept(&self, channel: Channel<Msg>, auth: Arc<Mutex<AuthDb>>) -> bool {
        self.incoming.lock().take().is_some_and(|tx| tx.send((channel, auth)).is_ok())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Scene {
    calm: bool,
    distance_step: u8,
}

struct Host {
    principal: PrincipalId,
    fingerprint: String,
    auth: Arc<Mutex<AuthDb>>,
    report: Cell<Option<oneshot::Sender<Scene>>>,
}

impl Host {
    async fn serve(self, channel: Channel<Msg>) {
        let (reader, writer) = channel.into_stream().compat().split();
        let network = twoparty::VatNetwork::new(reader, writer, Side::Server, xr_reader_options());
        let host: xr_host::Client = capnp_rpc::new_client(self);
        let rpc = RpcSystem::new(Box::new(network), Some(host.client));
        let disconnect = rpc.get_disconnector();
        let mut task = tokio::task::spawn_local(rpc);
        if timeout(CHANNEL_LIMIT, &mut task).await.is_err() {
            let _ = timeout(Duration::from_secs(1), disconnect).await;
            task.abort();
        }
    }

    async fn verify(&self) -> capnp::Result<()> {
        if !binding_is_current(&self.auth, &self.fingerprint, self.principal, KeyRole::Unknown).await {
            return Err(capnp::Error::failed("XR key binding changed".into()));
        }
        Ok(())
    }
}

impl xr_host::Server for Host {
    async fn probe(
        self: Rc<Self>,
        params: xr_host::ProbeParams,
        mut results: xr_host::ProbeResults,
    ) -> capnp::Result<()> {
        // Consume the one report before any await, including on a bad version.
        let report = self.report.take()
            .ok_or_else(|| capnp::Error::failed("only one XR probe per channel".into()))?;
        let request = params.get()?;
        if request.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!("expected XR wire version {XR_WIRE_VERSION}")));
        }
        let headset = request.get_headset()?;
        self.verify().await?;
        let mut inspect = headset.inspect_request();
        inspect.get().set_wire_version(XR_WIRE_VERSION);
        let response = timeout(INSPECT_LIMIT, inspect.send().promise).await
            .map_err(|_| capnp::Error::failed("XR inspection timed out".into()))??;
        let scene = response.get()?.get_scene()?;
        let distance_step = scene.get_distance_step();
        if !(1..=9).contains(&distance_step) {
            return Err(capnp::Error::failed("XR distance step must be 1..9".into()));
        }
        self.verify().await?;
        report.send(Scene { calm: scene.get_calm(), distance_step })
            .map_err(|_| capnp::Error::disconnected("XR observer disconnected".into()))?;
        results.get().set_wire_version(XR_WIRE_VERSION);
        Ok(())
    }
}

mod tests;
