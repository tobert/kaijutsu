//! `kaijutsu-xr` SSH subsystem (`xr.capnp`, Protocol v2).
//!
//! Admits verified live `KeyRole::User` keys and enrolled `KeyRole::Device`
//! keys (plus disposable `KeyRole::Unknown` loopback rehearsal fixtures under
//! `#[cfg(test)]`). Live headset sessions register in [`Kernel::xr_registry`]
//! via an RAII [`XrAttachGuard`] so `kj xr` commands flow directly to the
//! headset's `Headset.applyCommand` capability and unregister cleanly on drop.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use capnp_rpc::{RpcSystem, rpc_twoparty_capnp::Side, twoparty};
use futures::AsyncReadExt;
use kaijutsu_kernel::xr_registry::{XrAttachGuard, XrCommandRequest};
use kaijutsu_types::{
    BlockKind, ContentType, ContextId, PrincipalId, Role, SessionId, Status, XR_WIRE_VERSION,
    XrCommandReply,
};
use kaijutsu_wire::{
    parse_xr_command_reply, parse_xr_scene_state, set_xr_command, xr_capnp::xr_host,
    xr_reader_options,
};
use parking_lot::Mutex;
use russh::{Channel, server::Msg};
use tokio::sync::mpsc;
#[cfg(test)]
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

use crate::console_assist_wire::Reader;
use crate::rpc::ServerRegistry;

use super::{AuthDb, KeyRole, binding_is_current};

const CHANNEL_LIMIT: Duration = Duration::from_secs(5);
const INSPECT_LIMIT: Duration = Duration::from_secs(2);
const COMMAND_LIMIT: Duration = Duration::from_secs(5);

#[cfg(test)]
type Incoming = (Channel<Msg>, Arc<Mutex<AuthDb>>);

#[cfg(test)]
pub(super) struct Rehearsal {
    principal: PrincipalId,
    fingerprint: String,
    incoming: Mutex<Option<oneshot::Sender<Incoming>>>,
}

#[cfg(test)]
impl Rehearsal {
    fn new(principal: PrincipalId, fingerprint: String) -> (Self, oneshot::Receiver<Scene>) {
        // The SSH handler is Send, the RPC system is not. Hand just one
        // verified channel to the fixture's LocalSet, even across reconnects.
        let (incoming, channel) = oneshot::channel::<Incoming>();
        let (report, observed) = oneshot::channel();
        let fixture = Self {
            principal,
            fingerprint: fingerprint.clone(),
            incoming: Mutex::new(Some(incoming)),
        };
        tokio::task::spawn_local(async move {
            if let Ok((channel, auth)) = channel.await {
                Host {
                    principal,
                    role: KeyRole::Unknown,
                    fingerprint,
                    auth,
                    registry: None,
                    session_id: SessionId::new(),
                    conn_cancel: CancellationToken::new(),
                    attached: Rc::new(Cell::new(false)),
                    report: Cell::new(Some(report)),
                }
                .serve(channel)
                .await;
            }
        });
        (fixture, observed)
    }

    pub(super) fn matches(&self, principal: PrincipalId, role: KeyRole, fingerprint: &str) -> bool {
        role == KeyRole::Unknown && principal == self.principal && fingerprint == self.fingerprint
    }

    pub(super) fn accept(&self, channel: Channel<Msg>, auth: Arc<Mutex<AuthDb>>) -> bool {
        self.incoming
            .lock()
            .take()
            .is_some_and(|tx| tx.send((channel, auth)).is_ok())
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
struct Scene {
    calm: bool,
    distance_step: u8,
}

/// Spawn a live `kaijutsu-xr` RPC session on a dedicated OS thread with a
/// current-thread Tokio runtime and `LocalSet` (required by `capnp-rpc`).
pub(super) fn spawn_xr_session_thread(
    channel: Channel<Msg>,
    principal: PrincipalId,
    role: KeyRole,
    fingerprint: String,
    registry: Arc<ServerRegistry>,
) -> bool {
    let session_id = SessionId::new();
    let label = format!("kj-xr-{}-{}", principal.short(), session_id.short());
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
                registry: Some(registry),
                session_id,
                conn_cancel: CancellationToken::new(),
                attached: Rc::new(Cell::new(false)),
                #[cfg(test)]
                report: Cell::new(None),
            }
            .serve(channel)
            .await;
        });
    }) {
        log::error!("Failed to spawn XR thread {label}: {e}");
        return false;
    }
    true
}

/// Verify that the XR channel's SSH key still has live standing in `auth.db`.
async fn verify_xr_standing(
    auth: &Arc<Mutex<AuthDb>>,
    fingerprint: &str,
    principal: PrincipalId,
    role: KeyRole,
    allow_rehearsal_unknown: bool,
) -> capnp::Result<()> {
    if !binding_is_current(auth, fingerprint, principal, role).await {
        return Err(capnp::Error::failed("XR key binding changed".into()));
    }
    match role {
        KeyRole::User => Ok(()),
        KeyRole::Device => {
            let db = auth.clone();
            let fp = fingerprint.to_owned();
            let enrolled = tokio::task::spawn_blocking(move || db.lock().enrolled_owner(&fp, principal))
                .await
                .is_ok_and(|res| matches!(res, Ok(Some(_))));
            if !enrolled {
                return Err(capnp::Error::failed(
                    "XR device key enrollment revoked".into(),
                ));
            }
            Ok(())
        }
        KeyRole::Unknown if allow_rehearsal_unknown => Ok(()),
        _ => Err(capnp::Error::failed("XR key role not permitted".into())),
    }
}

struct Host {
    principal: PrincipalId,
    role: KeyRole,
    fingerprint: String,
    auth: Arc<Mutex<AuthDb>>,
    registry: Option<Arc<ServerRegistry>>,
    session_id: SessionId,
    conn_cancel: CancellationToken,
    attached: Rc<Cell<bool>>,
    #[cfg(test)]
    report: Cell<Option<oneshot::Sender<Scene>>>,
}

impl Host {
    async fn serve(self, channel: Channel<Msg>) {
        let attached = self.attached.clone();
        let conn_cancel = self.conn_cancel.clone();
        let is_rehearsal = self.registry.is_none();
        let (reader, writer) = channel.into_stream().compat().split();
        let network = twoparty::VatNetwork::new(reader, writer, Side::Server, xr_reader_options());
        let host: xr_host::Client = capnp_rpc::new_client(self);
        let rpc = RpcSystem::new(Box::new(network), Some(host.client));
        let disconnect = rpc.get_disconnector();
        let mut task = tokio::task::spawn_local(rpc);

        if is_rehearsal {
            if timeout(CHANNEL_LIMIT, &mut task).await.is_err() {
                let _ = timeout(Duration::from_secs(1), disconnect).await;
                task.abort();
            }
        } else {
            // Unattached channels still expire after `CHANNEL_LIMIT`; once
            // `attachHeadset` succeeds, the live session runs until EOF.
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
                        // Attached: wait for the RPC system to finish normally.
                        let _ = (&mut task).await;
                        break;
                    }
                }
            }
        }
        conn_cancel.cancel();
    }

    async fn verify(&self) -> capnp::Result<()> {
        verify_xr_standing(
            &self.auth,
            &self.fingerprint,
            self.principal,
            self.role,
            cfg!(test) && self.registry.is_none(),
        )
        .await
    }
}

impl xr_host::Server for Host {
    async fn probe(
        self: Rc<Self>,
        params: xr_host::ProbeParams,
        mut results: xr_host::ProbeResults,
    ) -> capnp::Result<()> {
        #[cfg(test)]
        let report = if self.registry.is_none() {
            Some(
                self.report
                    .take()
                    .ok_or_else(|| capnp::Error::failed("only one XR probe per channel".into()))?,
            )
        } else {
            None
        };
        let request = params.get()?;
        if request.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!(
                "expected XR wire version {XR_WIRE_VERSION}"
            )));
        }
        let headset = request.get_headset()?;
        self.verify().await?;
        let mut inspect = headset.inspect_request();
        inspect.get().set_wire_version(XR_WIRE_VERSION);
        let response = timeout(INSPECT_LIMIT, inspect.send().promise)
            .await
            .map_err(|_| capnp::Error::failed("XR inspection timed out".into()))??;
        let scene = response.get()?.get_scene()?;
        let distance_step = scene.get_distance_step();
        if !(1..=9).contains(&distance_step) {
            return Err(capnp::Error::failed("XR distance step must be 1..9".into()));
        }
        self.verify().await?;
        #[cfg(test)]
        if let Some(report) = report {
            report
                .send(Scene {
                    calm: scene.get_calm(),
                    distance_step,
                })
                .map_err(|_| capnp::Error::disconnected("XR observer disconnected".into()))?;
        }
        results.get().set_wire_version(XR_WIRE_VERSION);
        Ok(())
    }

    async fn attach_headset(
        self: Rc<Self>,
        params: xr_host::AttachHeadsetParams,
        mut results: xr_host::AttachHeadsetResults,
    ) -> capnp::Result<()> {
        let request = params.get()?;
        if request.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!(
                "expected XR wire version {XR_WIRE_VERSION}"
            )));
        }
        if self.attached.get() {
            return Err(capnp::Error::failed(
                "an XR headset is already attached on this channel".into(),
            ));
        }
        let headset = request.get_headset()?;
        let instance_raw = request.get_instance()?.to_str()?;
        let instance = if instance_raw.trim().is_empty() {
            format!("xr-{}", self.session_id.short())
        } else {
            instance_raw.trim().to_string()
        };
        self.verify().await?;
        self.attached.set(true);

        let issued_choices: Rc<std::cell::RefCell<std::collections::HashMap<String, IssuedChoice>>> =
            Rc::new(std::cell::RefCell::new(std::collections::HashMap::new()));
        let attached_flag = self.attached.clone();

        if let Some(registry) = self.registry.clone() {
            let (tx, mut rx) = mpsc::channel::<XrCommandRequest>(16);
            let owner_principal = resolve_xr_owner(&self.auth, &self.fingerprint, self.principal, self.role);
            let target_ctx = resolve_default_xr_context(
                &registry,
                self.principal,
                &self.fingerprint,
                &self.auth,
            );
            let info = registry.kernel.kernel.xr_registry().write().attach(
                self.session_id,
                self.principal,
                owner_principal,
                instance.clone(),
                target_ctx,
                tx,
            );
            let guard = XrAttachGuard::new(registry.kernel.kernel.clone(), info.attach_id);
            let conn_cancel = self.conn_cancel.clone();
            let auth = self.auth.clone();
            let fingerprint = self.fingerprint.clone();
            let principal = self.principal;
            let role = self.role;
            let choices_for_task = issued_choices.clone();
            let registry_for_task = registry.clone();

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
                        XrCommandRequest::Inspect { reply } => {
                            if reply.is_closed() {
                                continue;
                            }
                            if let Err(e) =
                                verify_xr_standing(&auth, &fingerprint, principal, role, false)
                                    .await
                            {
                                let _ = reply.send(Err(e.to_string()));
                                break;
                            }
                            let mut inspect = headset.inspect_request();
                            inspect.get().set_wire_version(XR_WIRE_VERSION);
                            let out = match timeout(INSPECT_LIMIT, inspect.send().promise).await {
                                Ok(Ok(resp)) => match resp
                                    .get()
                                    .and_then(|r| r.get_scene())
                                    .map_err(kaijutsu_wire::DecodeError::from)
                                    .and_then(parse_xr_scene_state)
                                {
                                    Ok(scene) => {
                                        if let Err(e) = verify_xr_standing(
                                            &auth,
                                            &fingerprint,
                                            principal,
                                            role,
                                            false,
                                        )
                                        .await
                                        {
                                            let _ = reply.send(Err(e.to_string()));
                                            break;
                                        }
                                        Ok(scene)
                                    }
                                    Err(e) => Err(format!("invalid XR SceneState: {e}")),
                                },
                                Ok(Err(e)) => Err(format!("XR inspect RPC failed: {e}")),
                                Err(_) => Err("XR inspection timed out".into()),
                            };
                            let _ = reply.send(out);
                        }
                        XrCommandRequest::Apply {
                            cue_id,
                            command,
                            source_context,
                            caller_principal,
                            reply,
                        } => {
                            if reply.is_closed() {
                                continue;
                            }
                            if let Err(e) =
                                verify_xr_standing(&auth, &fingerprint, principal, role, false)
                                    .await
                            {
                                let _ = reply.send(XrCommandReply::outcome_unknown(e.to_string()));
                                break;
                            }
                            if !xr_headset_authorized_for_context(
                                &registry_for_task,
                                &auth,
                                &fingerprint,
                                principal,
                                role,
                                source_context,
                                caller_principal,
                            ) {
                                let _ = reply.send(XrCommandReply::rejected(
                                    "headset is not authorized for the command's source context",
                                    None,
                                ));
                                continue;
                            }
                            let choice_options = match &command {
                                kaijutsu_types::XrCommand::Choices { options, .. } => {
                                    Some(options.clone())
                                }
                                _ => None,
                            };
                            let mut rpc_req = headset.apply_command_request();
                            {
                                let mut p = rpc_req.get();
                                p.set_wire_version(XR_WIRE_VERSION);
                                p.set_cue_id(&cue_id);
                                set_xr_command(p.init_command(), &command);
                            }
                            let out = match timeout(COMMAND_LIMIT, rpc_req.send().promise).await {
                                Ok(Ok(resp)) => {
                                    if let Err(e) = verify_xr_standing(
                                        &auth,
                                        &fingerprint,
                                        principal,
                                        role,
                                        false,
                                    )
                                    .await
                                    {
                                        let _ = reply
                                            .send(XrCommandReply::outcome_unknown(e.to_string()));
                                        break;
                                    }
                                    match resp
                                        .get()
                                        .and_then(|r| r.get_outcome())
                                        .map_err(kaijutsu_wire::DecodeError::from)
                                        .and_then(parse_xr_command_reply)
                                    {
                                        Ok(parsed) => {
                                            if parsed.outcome == kaijutsu_types::XrCommandOutcome::Applied
                                                && let (Some(ctx), Some(options)) =
                                                    (source_context, choice_options)
                                            {
                                                let mut map = choices_for_task.borrow_mut();
                                                if map.len() >= MAX_PENDING_XR_CHOICES
                                                    && let Some(oldest_key) = map.keys().next().cloned()
                                                {
                                                    map.remove(&oldest_key);
                                                }
                                                map.insert(
                                                    cue_id.clone(),
                                                    IssuedChoice {
                                                        context: ctx,
                                                        options,
                                                    },
                                                );
                                            }
                                            parsed
                                        }
                                        Err(e) => XrCommandReply::outcome_unknown(format!(
                                            "malformed XR outcome: {e}"
                                        )),
                                    }
                                }
                                Ok(Err(e)) => XrCommandReply::outcome_unknown(format!(
                                    "headset applyCommand failed: {e}"
                                )),
                                Err(_) => XrCommandReply::outcome_unknown(format!(
                                    "headset applyCommand timed out after {COMMAND_LIMIT:?}"
                                )),
                            };
                            let _ = reply.send(out);
                        }
                    }
                }
                log::debug!("XR headset session '{}' command bridge ended", instance);
            });
        }

        let session: kaijutsu_wire::xr_capnp::xr_session::Client =
            capnp_rpc::new_client(LiveXrSession {
                principal: self.principal,
                role: self.role,
                fingerprint: self.fingerprint.clone(),
                auth: self.auth.clone(),
                registry: self.registry.clone(),
                session_id: self.session_id,
                issued_choices,
            });
        results.get().set_session(session);
        results.get().set_wire_version(XR_WIRE_VERSION);
        Ok(())
    }
}

const MAX_PENDING_XR_CHOICES: usize = 64;

#[derive(Debug, Clone)]
struct IssuedChoice {
    context: ContextId,
    options: Vec<String>,
}

fn resolve_xr_owner(
    auth: &Arc<Mutex<AuthDb>>,
    fingerprint: &str,
    principal: PrincipalId,
    role: KeyRole,
) -> Option<PrincipalId> {
    match role {
        KeyRole::User => Some(principal),
        KeyRole::Device => auth.lock().enrolled_owner(fingerprint, principal).ok().flatten(),
        _ => None,
    }
}

/// Verify that the attached headset is authorized to receive a command from
/// `source_context` / `caller_principal`.
fn xr_headset_authorized_for_context(
    registry: &ServerRegistry,
    auth: &Arc<Mutex<AuthDb>>,
    fingerprint: &str,
    principal: PrincipalId,
    role: KeyRole,
    source_context: Option<ContextId>,
    caller_principal: PrincipalId,
) -> bool {
    let owner = resolve_xr_owner(auth, fingerprint, principal, role);
    let Some(ctx) = source_context else {
        return principal == caller_principal || owner == Some(caller_principal);
    };
    let reader = Reader::new(principal, Some(fingerprint.to_string()), Some(auth.clone()));
    if reader.may_read(&registry.kernel.kernel, ctx).is_ok() {
        return true;
    }
    // For an enrolled Device headset, allow contexts owned by its enrolled owner.
    if role == KeyRole::Device
        && let Some(enrolled_owner) = owner
        && registry
            .kernel
            .kernel_db
            .lock()
            .live_lineage_root(ctx)
            .ok()
            .flatten()
            == Some(enrolled_owner)
    {
        return true;
    }
    false
}

/// Find the most recent readable live context for an XR session's principal so
/// `reportChoiceSelected` has a safe default target without guessing a private
/// or unauthorized context.
fn resolve_default_xr_context(
    registry: &ServerRegistry,
    principal: PrincipalId,
    fingerprint: &str,
    auth: &Arc<Mutex<AuthDb>>,
) -> Option<ContextId> {
    let reader = Reader::new(principal, Some(fingerprint.to_string()), Some(auth.clone()));
    // Prefer the principal's (or enrolled owner's) live root/console context
    // when materialized and readable, otherwise fall back to the newest
    // materialized readable conversation context.
    let owner_hint = auth
        .lock()
        .enrolled_owner(fingerprint, principal)
        .ok()
        .flatten();
    let preferred_ids: Vec<ContextId> = {
        let db = registry.kernel.kernel_db.lock();
        let mut ids = Vec::new();
        for p in std::iter::once(principal).chain(owner_hint) {
            if let Ok(Some(sheet)) = db.get_character(p) {
                if let Some(ctx) = sheet.root_ctx {
                    ids.push(ctx);
                }
                if let Some(ctx) = sheet.console_ctx {
                    ids.push(ctx);
                }
            }
        }
        ids
    };
    for ctx in preferred_ids {
        if registry.kernel.documents.contains(ctx)
            && reader.may_read(&registry.kernel.kernel, ctx).is_ok()
        {
            return Some(ctx);
        }
    }
    let contexts = registry
        .kernel
        .kernel_db
        .lock()
        .list_active_contexts()
        .ok()?;
    contexts
        .into_iter()
        .filter(|row| !row.is_archived() && registry.kernel.documents.contains(row.context_id))
        .filter(|row| reader.may_read(&registry.kernel.kernel, row.context_id).is_ok())
        .max_by_key(|row| row.last_activity_at.unwrap_or(row.created_at))
        .map(|row| row.context_id)
}

struct LiveXrSession {
    principal: PrincipalId,
    role: KeyRole,
    fingerprint: String,
    auth: Arc<Mutex<AuthDb>>,
    registry: Option<Arc<ServerRegistry>>,
    session_id: SessionId,
    issued_choices: Rc<std::cell::RefCell<std::collections::HashMap<String, IssuedChoice>>>,
}

impl LiveXrSession {
    async fn verify(&self) -> capnp::Result<()> {
        verify_xr_standing(
            &self.auth,
            &self.fingerprint,
            self.principal,
            self.role,
            cfg!(test) && self.registry.is_none(),
        )
        .await
    }
}

impl kaijutsu_wire::xr_capnp::xr_session::Server for LiveXrSession {
    async fn ping(
        self: Rc<Self>,
        _params: kaijutsu_wire::xr_capnp::xr_session::PingParams,
        mut results: kaijutsu_wire::xr_capnp::xr_session::PingResults,
    ) -> capnp::Result<()> {
        self.verify().await?;
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        results.get().set_server_time_ns(ns);
        Ok(())
    }

    async fn report_choice_selected(
        self: Rc<Self>,
        params: kaijutsu_wire::xr_capnp::xr_session::ReportChoiceSelectedParams,
        _results: kaijutsu_wire::xr_capnp::xr_session::ReportChoiceSelectedResults,
    ) -> capnp::Result<()> {
        self.verify().await?;
        let p = params.get()?;
        let cue_id = p.get_cue_id()?.to_str()?.trim().to_string();
        let option_index = p.get_option_index();
        let option_label = p.get_option_label()?.to_str()?.trim().to_string();
        if cue_id.is_empty() || option_label.is_empty() {
            return Err(capnp::Error::failed(
                "reportChoiceSelected requires non-empty cueId and optionLabel".into(),
            ));
        }

        let Some(registry) = self.registry.as_ref() else {
            return Ok(());
        };
        let issued = {
            let map = self.issued_choices.borrow();
            let Some(issued) = map.get(&cue_id) else {
                return Err(capnp::Error::failed(
                    "reportChoiceSelected: unknown or already-consumed XR choice cue".into(),
                ));
            };
            let idx = option_index as usize;
            let Some(expected_label) = issued.options.get(idx) else {
                return Err(capnp::Error::failed(format!(
                    "reportChoiceSelected: optionIndex {option_index} is out of range"
                )));
            };
            if expected_label != &option_label {
                return Err(capnp::Error::failed(
                    "reportChoiceSelected: optionLabel does not match issued choice option".into(),
                ));
            }
            issued.clone()
        };
        let target_ctx = issued.context;

        if !xr_headset_authorized_for_context(
            registry,
            &self.auth,
            &self.fingerprint,
            self.principal,
            self.role,
            Some(target_ctx),
            self.principal,
        ) {
            return Err(capnp::Error::failed(
                "XR choice target context is not readable by this principal".into(),
            ));
        }

        // Consume the cue so it cannot be replayed.
        if self.issued_choices.borrow_mut().remove(&cue_id).is_none() {
            return Err(capnp::Error::failed(
                "reportChoiceSelected: XR choice cue was already consumed".into(),
            ));
        }

        let content = format!(
            "XR choice selected (cue {cue_id}, option #{option_index}): {option_label} [session {}]",
            self.session_id.short()
        );
        registry
            .kernel
            .documents
            .insert_block_as(
                target_ctx,
                None,
                None,
                Role::User,
                BlockKind::Notification,
                content,
                Status::Done,
                ContentType::Plain,
                Some(self.principal),
            )
            .map_err(|e| capnp::Error::failed(format!("failed to record XR choice: {e}")))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests;
