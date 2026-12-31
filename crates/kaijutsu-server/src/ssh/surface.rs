//! `kaijutsu-surface` SSH subsystem (`surface.capnp`).
//!
//! Admits verified live `KeyRole::User` keys and enrolled `KeyRole::Device`
//! keys. Live surface sessions register in [`Kernel::surface_registry`] via an
//! RAII [`SurfaceAttachGuard`] so `kj surface` commands flow directly to the
//! surface's `SurfaceClient` capability and unregister cleanly on disconnect.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use capnp_rpc::{RpcSystem, rpc_twoparty_capnp::Side, twoparty};
use futures::AsyncReadExt;
use kaijutsu_kernel::surface_registry::{SurfaceAttachGuard, SurfaceCommandRequest};
use kaijutsu_types::{PrincipalId, SessionId, SurfaceCommandOutcome, SurfaceCommandReply};
use kaijutsu_wire::{
    parse_surface_command_reply, parse_surface_hello, parse_surface_state, set_surface_command,
    surface_capnp::{surface_host, surface_session},
    surface_reader_options,
};
use parking_lot::Mutex;
use russh::{Channel, server::Msg};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

use crate::rpc::ServerRegistry;

use super::{AuthDb, KeyRole, binding_is_current};

const CHANNEL_LIMIT: Duration = Duration::from_secs(5);
const INSPECT_LIMIT: Duration = Duration::from_secs(2);
const COMMAND_LIMIT: Duration = Duration::from_secs(6);

/// Spawn a live `kaijutsu-surface` RPC session on a dedicated OS thread with a
/// current-thread Tokio runtime and `LocalSet` (required by `capnp-rpc`).
pub(super) fn spawn_surface_session_thread(
    channel: Channel<Msg>,
    principal: PrincipalId,
    role: KeyRole,
    fingerprint: String,
    registry: Arc<ServerRegistry>,
) -> bool {
    let session_id = SessionId::new();
    let label = format!("kj-surf-{}-{}", principal.short(), session_id.short());
    let thread_label = label.clone();
    let auth = registry.auth_db.clone();
    if let Err(e) = kaijutsu_kernel::spawn_kaish_thread(label.clone(), move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                log::error!("Failed to build tokio runtime for {thread_label}: {e}");
                return;
            }
        };
        let _entered = rt.enter();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            Host {
                principal,
                role,
                fingerprint,
                auth,
                registry,
                session_id,
                conn_cancel: CancellationToken::new(),
                attached: Rc::new(Cell::new(false)),
            }
            .serve(channel)
            .await;
        });
    }) {
        log::error!("Failed to spawn surface thread {label}: {e}");
        return false;
    }
    true
}

/// Verify that the surface channel's SSH key still has live standing in `auth.db`
/// (and for `KeyRole::Device`, still belongs to the same `expected_owner`).
async fn verify_surface_standing(
    auth: &Arc<Mutex<AuthDb>>,
    fingerprint: &str,
    principal: PrincipalId,
    role: KeyRole,
    expected_owner: Option<PrincipalId>,
) -> capnp::Result<()> {
    if !binding_is_current(auth, fingerprint, principal, role).await {
        return Err(capnp::Error::failed("surface key binding changed".into()));
    }
    match role {
        KeyRole::User => Ok(()),
        KeyRole::Device => {
            let db = auth.clone();
            let fp = fingerprint.to_owned();
            let current_owner = tokio::task::spawn_blocking(move || db.lock().enrolled_owner(&fp, principal))
                .await
                .map_err(|e| capnp::Error::failed(format!("surface auth check failed: {e}")))?
                .map_err(|e| capnp::Error::failed(format!("surface auth db error: {e}")))?;
            match (current_owner, expected_owner) {
                (Some(cur), Some(exp)) if cur == exp => Ok(()),
                (Some(_), None) => Ok(()),
                _ => Err(capnp::Error::failed(
                    "surface device key enrollment revoked or owner changed".into(),
                )),
            }
        }
        _ => Err(capnp::Error::failed("surface key role not permitted".into())),
    }
}

fn resolve_surface_owner(
    auth: &Arc<Mutex<AuthDb>>,
    fingerprint: &str,
    principal: PrincipalId,
    role: KeyRole,
) -> Option<PrincipalId> {
    match role {
        KeyRole::User => Some(principal),
        KeyRole::Device => auth
            .lock()
            .enrolled_owner(fingerprint, principal)
            .ok()
            .flatten(),
        _ => None,
    }
}

struct Host {
    principal: PrincipalId,
    role: KeyRole,
    fingerprint: String,
    auth: Arc<Mutex<AuthDb>>,
    registry: Arc<ServerRegistry>,
    session_id: SessionId,
    conn_cancel: CancellationToken,
    attached: Rc<Cell<bool>>,
}

impl Host {
    async fn serve(self, channel: Channel<Msg>) {
        let attached = self.attached.clone();
        let conn_cancel = self.conn_cancel.clone();
        let (reader, writer) = channel.into_stream().compat().split();
        let network =
            twoparty::VatNetwork::new(reader, writer, Side::Server, surface_reader_options());
        let host: surface_host::Client = capnp_rpc::new_client(self);
        let rpc = RpcSystem::new(Box::new(network), Some(host.client));
        let disconnect = rpc.get_disconnector();
        let mut task = tokio::task::spawn_local(rpc);

        // Unattached channels expire after CHANNEL_LIMIT; once attachSurface
        // succeeds, the live session runs until EOF.
        let deadline = tokio::time::sleep(CHANNEL_LIMIT);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut task => break,
                _ = &mut deadline => {
                    if !attached.get() {
                        let _ = timeout(Duration::from_secs(1), disconnect).await;
                        task.abort();
                        break;
                    }
                    let _ = (&mut task).await;
                    break;
                }
            }
        }
        conn_cancel.cancel();
    }
}

impl surface_host::Server for Host {
    async fn attach_surface(
        self: Rc<Self>,
        params: surface_host::AttachSurfaceParams,
        mut results: surface_host::AttachSurfaceResults,
    ) -> capnp::Result<()> {
        let request = params.get()?;
        kaijutsu_types::check_protocol_major(request.get_protocol_major())
            .map_err(capnp::Error::failed)?;
        if self.attached.get() {
            return Err(capnp::Error::failed(
                "a surface is already attached on this channel".into(),
            ));
        }
        let surface_client = request.get_surface()?;
        let hello = parse_surface_hello(request.get_hello()?).map_err(capnp::Error::from)?;
        // Claim the slot before awaiting so concurrent attachSurface calls cannot race.
        self.attached.set(true);
        if let Err(e) =
            verify_surface_standing(&self.auth, &self.fingerprint, self.principal, self.role, None)
                .await
        {
            self.attached.set(false);
            return Err(e);
        }

        let key_comment = self
            .auth
            .lock()
            .get_key(&self.fingerprint)
            .ok()
            .flatten()
            .and_then(|rec| rec.comment);
        let owner_principal =
            resolve_surface_owner(&self.auth, &self.fingerprint, self.principal, self.role);

        let (tx, mut rx) = mpsc::channel::<SurfaceCommandRequest>(16);
        let info = self.registry.kernel.kernel.surface_registry().write().attach(
            self.session_id,
            self.principal,
            owner_principal,
            key_comment,
            self.fingerprint.clone(),
            hello,
            tx,
        );
        let attach_id = info.attach_id;
        let guard = SurfaceAttachGuard::new(self.registry.kernel.kernel.clone(), attach_id);
        let attached_flag = self.attached.clone();
        let conn_cancel = self.conn_cancel.clone();
        let auth = self.auth.clone();
        let fingerprint = self.fingerprint.clone();
        let principal = self.principal;
        let role = self.role;
        let kernel = self.registry.kernel.kernel.clone();

        tokio::task::spawn_local(async move {
            struct AttachedFlagGuard(Rc<Cell<bool>>);
            impl Drop for AttachedFlagGuard {
                fn drop(&mut self) {
                    self.0.set(false);
                }
            }
            let _flag_guard = AttachedFlagGuard(attached_flag);
            let _guard = guard;

            loop {
                let req = tokio::select! {
                    _ = conn_cancel.cancelled() => break,
                    maybe = rx.recv() => match maybe {
                        Some(req) => req,
                        None => break,
                    },
                };
                match req {
                    SurfaceCommandRequest::Inspect { reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if let Err(e) = verify_surface_standing(
                            &auth,
                            &fingerprint,
                            principal,
                            role,
                            owner_principal,
                        )
                        .await
                        {
                            let _ = reply.send(Err(e.to_string()));
                            conn_cancel.cancel();
                            break;
                        }
                        let inspect = surface_client.inspect_request();
                        let out = match timeout(INSPECT_LIMIT, inspect.send().promise).await {
                            Ok(Ok(resp)) => match resp
                                .get()
                                .and_then(|r| r.get_state())
                                .map_err(kaijutsu_wire::DecodeError::from)
                                .and_then(parse_surface_state)
                            {
                                Ok(state) => {
                                    kernel.surface_registry().write().update_state(attach_id, state.clone());
                                    Ok(state)
                                }
                                Err(e) => Err(e.to_string()),
                            },
                            Ok(Err(e)) => Err(e.to_string()),
                            Err(_) => Err("surface inspect timed out".into()),
                        };
                        let _ = reply.send(out);
                    }
                    SurfaceCommandRequest::Apply {
                        cue_id,
                        command,
                        reply,
                        ..
                    } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if let Err(e) = verify_surface_standing(
                            &auth,
                            &fingerprint,
                            principal,
                            role,
                            owner_principal,
                        )
                        .await
                        {
                            let _ = reply.send(SurfaceCommandReply {
                                outcome: SurfaceCommandOutcome::Rejected {
                                    detail: e.to_string(),
                                },
                                state: None,
                            });
                            conn_cancel.cancel();
                            break;
                        }
                        let mut call = surface_client.apply_command_request();
                        {
                            let mut p = call.get();
                            p.set_cue_id(&cue_id);
                            set_surface_command(p.init_command(), &command);
                        }
                        let out = match timeout(COMMAND_LIMIT, call.send().promise).await {
                            Ok(Ok(resp)) => match resp
                                .get()
                                .and_then(|r| r.get_outcome())
                                .map_err(kaijutsu_wire::DecodeError::from)
                                .and_then(parse_surface_command_reply)
                            {
                                Ok(parsed) => {
                                    if let Some(ref st) = parsed.state {
                                        kernel
                                            .surface_registry()
                                            .write()
                                            .update_state(attach_id, st.clone());
                                    }
                                    parsed
                                }
                                Err(e) => SurfaceCommandReply {
                                    outcome: SurfaceCommandOutcome::Rejected {
                                        detail: e.to_string(),
                                    },
                                    state: None,
                                },
                            },
                            Ok(Err(_)) | Err(_) => SurfaceCommandReply {
                                outcome: SurfaceCommandOutcome::OutcomeUnknown,
                                state: None,
                            },
                        };
                        let _ = reply.send(out);
                    }
                }
            }
        });

        let session: surface_session::Client = capnp_rpc::new_client(LiveSurfaceSession {
            attach_id,
            principal: self.principal,
            owner_principal,
            role: self.role,
            fingerprint: self.fingerprint.clone(),
            auth: self.auth.clone(),
            kernel: self.registry.kernel.kernel.clone(),
            conn_cancel: self.conn_cancel.clone(),
        });
        results.get().set_session(session);
        Ok(())
    }
}

struct LiveSurfaceSession {
    attach_id: u64,
    principal: PrincipalId,
    owner_principal: Option<PrincipalId>,
    role: KeyRole,
    fingerprint: String,
    auth: Arc<Mutex<AuthDb>>,
    kernel: Arc<kaijutsu_kernel::Kernel>,
    conn_cancel: CancellationToken,
}

impl surface_session::Server for LiveSurfaceSession {
    async fn ping(
        self: Rc<Self>,
        _params: surface_session::PingParams,
        mut results: surface_session::PingResults,
    ) -> capnp::Result<()> {
        if let Err(e) = verify_surface_standing(
            &self.auth,
            &self.fingerprint,
            self.principal,
            self.role,
            self.owner_principal,
        )
        .await
        {
            self.conn_cancel.cancel();
            return Err(e);
        }
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        results.get().set_server_time_ns(now_ns);
        Ok(())
    }

    async fn update_state(
        self: Rc<Self>,
        params: surface_session::UpdateStateParams,
        _results: surface_session::UpdateStateResults,
    ) -> capnp::Result<()> {
        if let Err(e) = verify_surface_standing(
            &self.auth,
            &self.fingerprint,
            self.principal,
            self.role,
            self.owner_principal,
        )
        .await
        {
            self.conn_cancel.cancel();
            return Err(e);
        }
        let state = parse_surface_state(params.get()?.get_state()?).map_err(capnp::Error::from)?;
        self.kernel
            .surface_registry()
            .write()
            .update_state(self.attach_id, state);
        Ok(())
    }

    async fn set_aliases(
        self: Rc<Self>,
        params: surface_session::SetAliasesParams,
        _results: surface_session::SetAliasesResults,
    ) -> capnp::Result<()> {
        if let Err(e) = verify_surface_standing(
            &self.auth,
            &self.fingerprint,
            self.principal,
            self.role,
            self.owner_principal,
        )
        .await
        {
            self.conn_cancel.cancel();
            return Err(e);
        }
        let mut aliases = Vec::new();
        for item in params.get()?.get_aliases()? {
            aliases.push(item?.to_str()?.to_string());
        }
        self.kernel
            .surface_registry()
            .write()
            .set_aliases(self.attach_id, aliases);
        Ok(())
    }
}
