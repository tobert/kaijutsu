//! Dedicated `kaijutsu-kaishd` SSH subsystem speaking standalone `kaishd.capnp`.
//!
//! Runs a `!Send` `capnp-rpc` `twoparty::VatNetwork` on a `LocalSet` thread and
//! bridges it to `kaijutsu-kernel::execution::Registry`'s `Send` command channel.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use capnp::capability::Promise;
use capnp::message::ReaderOptions;
use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};
use futures::AsyncReadExt;
use kaijutsu_kernel::execution::{ProviderCommand, ProviderInfo, RunError};
use kaijutsu_types::PrincipalId;
use kaijutsu_types::kaishd::{
    CommitEvidence, CommitFingerprint, CommitRequest, InspectCommitReply,
    MAX_COMMIT_ADDED_BYTES, MAX_COMMIT_CWD_BYTES, MAX_COMMIT_EMAIL_BYTES, MAX_COMMIT_MESSAGE_BYTES,
    MAX_COMMIT_REMOTES_BYTES,
    MAX_OUTCOME_PAYLOAD_BYTES,
    FileEditMode, FileEditOutcome, FileEditReply, FileEditRequest, FileReadOutcome, FileReadReply,
    FileReadRequest, FileWriteOutcome, FileWriteReply, FileWriteRequest, Hello,
    KEEPALIVE_INTERVAL_SECS, KEEPALIVE_TIMEOUT_SECS, OpStatus, OpStatusState, Profile,
    READER_NESTING_LIMIT, READER_TRAVERSAL_LIMIT_WORDS, ReadArtifactOutcome, ReadArtifactReply,
    ReadArtifactRequest, Reject, RejectReason, RunKaishReply, RunKaishRequest, RunOutcome,
    Termination,
};
use tokio::sync::mpsc;
use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

use crate::kaishd_capnp::{self, kaishd_host, kaishd_provider, kaishd_session};

/// Explicit Cap'n Proto `ReaderOptions` used by both ends of `kaishd.capnp`.
pub fn kaishd_reader_options() -> ReaderOptions {
    let mut opts = ReaderOptions::new();
    opts.traversal_limit_in_words(Some(READER_TRAVERSAL_LIMIT_WORDS as usize));
    opts.nesting_limit(READER_NESTING_LIMIT);
    opts
}

/// Spawn a dedicated `LocalSet` thread via `spawn_kaish_thread` to run a
/// `kaijutsu-kaishd` Cap'n Proto RPC session on the accepted SSH channel.
pub(crate) fn spawn_session_thread(
    stream: russh::ChannelStream<russh::server::Msg>,
    fingerprint: String,
    kernel: Arc<kaijutsu_kernel::Kernel>,
    auth: Arc<parking_lot::Mutex<crate::AuthDb>>,
    principal: PrincipalId,
) -> bool {
    let label = format!("kjutsu-kaishd-{}", principal.short());
    kaijutsu_kernel::spawn_kaish_thread(label, move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                log::error!("Failed to build tokio runtime for kaishd session: {e}");
                return;
            }
        };
        let _entered = rt.enter();
        let local = tokio::task::LocalSet::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            local.block_on(&rt, async move {
                run_session(stream, fingerprint, kernel, auth, principal).await;
            });
        }));
    })
    .is_ok()
}

pub(crate) async fn run_session(
    stream: russh::ChannelStream<russh::server::Msg>,
    fingerprint: String,
    kernel: Arc<kaijutsu_kernel::Kernel>,
    auth: Arc<parking_lot::Mutex<crate::AuthDb>>,
    principal: PrincipalId,
) {
    let (reader, writer) = stream.compat().split();
    let disconnect = CancellationToken::new();

    let host = KaishdHostImpl {
        fingerprint,
        kernel,
        auth,
        principal,
        registered: Rc::new(Cell::new(false)),
        disconnect: disconnect.clone(),
    };
    let host_client: kaishd_host::Client = capnp_rpc::new_client(host);

    let network = twoparty::VatNetwork::new(
        reader,
        writer,
        rpc_twoparty_capnp::Side::Server,
        kaishd_reader_options(),
    );
    let rpc_system = RpcSystem::new(Box::new(network), Some(host_client.client));
    let disconnector = rpc_system.get_disconnector();
    let rpc_task = tokio::task::spawn_local(rpc_system);

    tokio::select! {
        res = rpc_task => {
            if let Ok(Err(e)) = res {
                tracing::debug!(target: "kaishd", event = "rpc_end", error = %e);
            }
        }
        _ = disconnect.cancelled() => {
            tracing::info!(target: "kaishd", event = "session_closed", reason = "server_disconnect");
            // Drive graceful VatNetwork shutdown so the SSH ChannelStream sends EOF immediately.
            let _ = tokio::time::timeout(Duration::from_secs(2), disconnector).await;
        }
    }
}

struct KaishdHostImpl {
    fingerprint: String,
    kernel: Arc<kaijutsu_kernel::Kernel>,
    auth: Arc<parking_lot::Mutex<crate::AuthDb>>,
    principal: PrincipalId,
    registered: Rc<Cell<bool>>,
    disconnect: CancellationToken,
}

#[allow(refining_impl_trait)]
impl kaishd_host::Server for KaishdHostImpl {
    fn register(
        self: Rc<Self>,
        params: kaishd_host::RegisterParams,
        mut results: kaishd_host::RegisterResults,
    ) -> Promise<(), capnp::Error> {
        // Latch: at most one `register` call per SSH channel.
        if self.registered.replace(true) {
            self.disconnect.cancel();
            return Promise::err(capnp::Error::failed(
                "register may only be called once per channel".into(),
            ));
        }

        let reader = match params.get() {
            Ok(r) => r,
            Err(e) => return Promise::err(e),
        };
        let hello = match reader.get_hello().and_then(read_hello) {
            Ok(h) => h,
            Err(e) => {
                self.disconnect.cancel();
                return Promise::err(e);
            }
        };
        let provider_client = match reader.get_provider() {
            Ok(p) => p,
            Err(e) => {
                self.disconnect.cancel();
                return Promise::err(e);
            }
        };

        let fingerprint = self.fingerprint.clone();
        let kernel = Arc::clone(&self.kernel);
        let auth = Arc::clone(&self.auth);
        let principal = self.principal;
        let disconnect = self.disconnect.clone();

        Promise::from_future(async move {
            // Confirm key is still an active Kaishd key for this principal before accepting.
            if !key_still_valid(&auth, &fingerprint, principal).await {
                disconnect.cancel();
                return Err(capnp::Error::failed(
                    "provider key revoked or reassigned".into(),
                ));
            }

            let (info, commands) = match kernel.execution().register(fingerprint.clone(), hello).await {
                Ok(pair) => pair,
                Err(reason) => {
                    tracing::info!(target: "kaishd", event = "registration", outcome = "refused", reason = %reason);
                    disconnect.cancel();
                    return Err(capnp::Error::failed(reason));
                }
            };

            tracing::info!(
                target: "kaishd",
                event = "registration",
                outcome = "accepted",
                attach_id = info.attach_id,
                conn_seq = info.conn_seq,
                profile = info.profile.as_str(),
            );

            // Spawn the !Send pump that dispatches kernel commands to `provider_client`
            // and runs 5s/15s keepalive pings + auth.db revocation checks.
            tokio::task::spawn_local(run_provider_pump(
                info,
                commands,
                provider_client,
                kernel,
                auth,
                principal,
                disconnect.clone(),
            ));

            let session: kaishd_session::Client = capnp_rpc::new_client(KaishdSessionImpl {
                disconnect,
            });
            results.get().set_session(session);
            Ok(())
        })
    }
}

struct KaishdSessionImpl {
    disconnect: CancellationToken,
}

#[allow(refining_impl_trait)]
impl kaishd_session::Server for KaishdSessionImpl {
    fn ping(
        self: Rc<Self>,
        _params: kaishd_session::PingParams,
        _results: kaishd_session::PingResults,
    ) -> Promise<(), capnp::Error> {
        if self.disconnect.is_cancelled() {
            return Promise::err(capnp::Error::disconnected("session closed".into()));
        }
        Promise::ok(())
    }
}

async fn run_provider_pump(
    info: ProviderInfo,
    mut commands: mpsc::Receiver<ProviderCommand>,
    provider: kaishd_provider::Client,
    kernel: Arc<kaijutsu_kernel::Kernel>,
    auth: Arc<parking_lot::Mutex<crate::AuthDb>>,
    principal: PrincipalId,
    disconnect: CancellationToken,
) {
    let mut keepalive = tokio::time::interval(Duration::from_secs(KEEPALIVE_INTERVAL_SECS));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await; // consume immediate first tick

    let mut revoked = false;

    loop {
        tokio::select! {
            biased;
            _ = disconnect.cancelled() => break,
            _ = keepalive.tick() => {
                // Re-check auth.db on keepalive ticks so idle revoked providers detach promptly.
                if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                    tracing::info!(target: "kaishd", event = "revoked_idle", attach_id = info.attach_id);
                    revoked = true;
                    break;
                }
                let ping_start = std::time::Instant::now();
                let ping_req = provider.ping_request();
                let ok = matches!(
                    tokio::time::timeout(
                        Duration::from_secs(KEEPALIVE_TIMEOUT_SECS),
                        ping_req.send().promise,
                    )
                    .await,
                    Ok(Ok(_))
                );
                let rtt_ms = ok.then(|| ping_start.elapsed().as_millis() as u64);
                kernel
                    .execution()
                    .record_heartbeat(&info.binding.provider, info.attach_id, rtt_ms, ok);
                if !ok {
                    tracing::info!(target: "kaishd", event = "keepalive_timeout", attach_id = info.attach_id);
                    break;
                }
            }
            maybe_cmd = commands.recv() => {
                let Some(cmd) = maybe_cmd else {
                    // Displaced by a newer attachment or registry dropped.
                    break;
                };
                match cmd {
                    ProviderCommand::Ping { reply } => {
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let res = provider_clone
                                .ping_request()
                                .send()
                                .promise
                                .await
                                .map(|_| ())
                                .map_err(|e| e.to_string());
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::RunKaish { request, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                            tracing::info!(target: "kaishd", event = "revoked_before_dispatch", attach_id = info.attach_id);
                            revoked = true;
                            drop(reply);
                            break;
                        }
                        let provider_clone = provider.clone();
                        let op_id = request.op_id.clone();
                        tokio::task::spawn_local(async move {
                            let start = std::time::Instant::now();
                            tracing::info!(target: "kaishd", event = "dispatch", op_id = %op_id);
                            let mut call = provider_clone.run_kaish_request();
                            write_run_kaish_request(call.get().init_req(), &request);
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .and_then(|r| r.get_res())
                                    .and_then(read_run_kaish_reply)
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let outcome = match &res {
                                Err(_) => "transport_error",
                                Ok(RunKaishReply::Rejected(_)) => "rejected",
                                Ok(RunKaishReply::Completed(_)) => "completed",
                            };
                            tracing::info!(
                                target: "kaishd",
                                event = "outcome",
                                op_id = %op_id,
                                outcome,
                                duration_us = start.elapsed().as_micros() as u64,
                            );
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::InspectCommit { request, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                            revoked = true;
                            let _ = reply.send(Err(RunError::Unavailable("provider key was revoked".into())));
                            break;
                        }
                        let provider = provider.clone();
                        tokio::task::spawn_local(async move {
                            if reply.is_closed() {
                                return;
                            }
                            let mut call = provider.inspect_commit_request();
                            write_commit_request(call.get().init_req(), &request);
                            let result = tokio::time::timeout(Duration::from_secs(15), call.send().promise).await;
                            let result = match result {
                                Ok(Ok(response)) => response.get().and_then(|r| r.get_res()).and_then(read_inspect_commit_reply)
                                    .map_err(|_| RunError::Unavailable("provider returned invalid guarded commit evidence".into())),
                                Ok(Err(e)) if e.kind == capnp::ErrorKind::Unimplemented => Err(guarded_commit_unsupported()),
                                Ok(Err(_)) => Err(RunError::Unavailable("guarded commit inspection failed on the provider".into())),
                                Err(_) => Err(RunError::Unavailable("guarded commit inspection timed out".into())),
                            };
                            let _ = reply.send(result);
                        });
                    }
                    ProviderCommand::RunGuardedCommit { request, expected_fingerprint, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                            revoked = true;
                            let _ = reply.send(Err(RunError::Unavailable("provider key was revoked; nothing ran".into())));
                            break;
                        }
                        let provider = provider.clone();
                        tokio::task::spawn_local(async move {
                            if reply.is_closed() {
                                return;
                            }
                            let mut call = provider.run_guarded_commit_request();
                            let mut params = call.get();
                            write_commit_request(params.reborrow().init_req(), &request);
                            let mut fp = params.init_expected_fingerprint();
                            fp.set_version(expected_fingerprint.version);
                            fp.set_digest(&expected_fingerprint.digest);
                            let result = match call.send().promise.await {
                                Ok(response) => response.get().and_then(|r| r.get_res()).and_then(read_guarded_run_reply)
                                    .map_err(|_| guarded_commit_stream_closed()),
                                Err(e) if e.kind == capnp::ErrorKind::Unimplemented => Err(guarded_commit_unsupported()),
                                Err(_) => Err(guarded_commit_stream_closed()),
                            };
                            let _ = reply.send(result);
                        });
                    }
                    ProviderCommand::QueryStatus { op_ids, reply } => {
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let mut call = provider_clone.query_status_request();
                            let mut list = call.get().init_op_ids(op_ids.len() as u32);
                            for (i, id) in op_ids.iter().enumerate() {
                                list.set(i as u32, id.as_str());
                            }
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .and_then(|r| r.get_statuses())
                                    .and_then(|list| {
                                        let mut out = Vec::with_capacity(list.len() as usize);
                                        for item in list.iter() {
                                            out.push(read_op_status(item)?);
                                        }
                                        Ok(out)
                                    })
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::Cancel { op_id, reply } => {
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let mut call = provider_clone.cancel_request();
                            call.get().set_op_id(&op_id);
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .map(|r| r.get_cancelled())
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::AwaitOp { op_id, reply } => {
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let mut call = provider_clone.await_op_request();
                            call.get().set_op_id(&op_id);
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .and_then(|r| r.get_status())
                                    .and_then(read_op_status)
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::FileRead { request, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                            revoked = true;
                            drop(reply);
                            break;
                        }
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let mut call = provider_clone.file_read_request();
                            write_file_read_request(call.get().init_req(), &request);
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .and_then(|r| r.get_res())
                                    .and_then(read_file_read_reply)
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::FileEdit { request, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                            revoked = true;
                            drop(reply);
                            break;
                        }
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let mut call = provider_clone.file_edit_request();
                            write_file_edit_request(call.get().init_req(), &request);
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .and_then(|r| r.get_res())
                                    .and_then(read_file_edit_reply)
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::FileWrite { request, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                            revoked = true;
                            drop(reply);
                            break;
                        }
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let mut call = provider_clone.file_write_request();
                            write_file_write_request(call.get().init_req(), &request);
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .and_then(|r| r.get_res())
                                    .and_then(read_file_write_reply)
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(res);
                        });
                    }
                    ProviderCommand::ReadArtifact { request, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if !key_still_valid(&auth, &info.binding.fingerprint, principal).await {
                            revoked = true;
                            drop(reply);
                            break;
                        }
                        let provider_clone = provider.clone();
                        tokio::task::spawn_local(async move {
                            let mut call = provider_clone.read_artifact_request();
                            write_read_artifact_request(call.get().init_req(), &request);
                            let res = match call.send().promise.await {
                                Ok(resp) => resp
                                    .get()
                                    .and_then(|r| r.get_res())
                                    .and_then(read_artifact_reply)
                                    .map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(res);
                        });
                    }
                }
            }
        }
    }

    // Strict attach_id teardown: never evicts a newer attachment.
    kernel
        .execution()
        .detach(&info.binding.provider, info.attach_id, revoked);
    disconnect.cancel();
}

async fn key_still_valid(
    auth: &Arc<parking_lot::Mutex<crate::AuthDb>>,
    fingerprint: &str,
    principal: PrincipalId,
) -> bool {
    let db = Arc::clone(auth);
    let fp = fingerprint.to_string();
    let lookup = tokio::task::spawn_blocking(move || db.lock().role_for(&fp));
    matches!(
        tokio::time::timeout(Duration::from_secs(5), lookup).await,
        Ok(Ok(Ok(Some((owner, crate::KeyRole::Kaishd))))) if owner == principal
    )
}

// ── Wire conversion helpers ──────────────────────────────────────────────────

fn read_hello(reader: kaishd_capnp::hello::Reader<'_>) -> capnp::Result<Hello> {
    let boot_slice = reader.get_boot_id()?;
    let boot_id: [u8; 16] = boot_slice
        .try_into()
        .map_err(|_| capnp::Error::failed("bootId must be exactly 16 bytes".into()))?;
    let profile = match reader.get_profile() {
        Ok(kaishd_capnp::Profile::ReadOnly) => Profile::ReadOnly,
        Ok(kaishd_capnp::Profile::Exec) => Profile::Exec,
        Err(capnp::NotInSchema(v)) => {
            return Err(capnp::Error::failed(format!("unsupported profile enum {v}")));
        }
    };
    let label_str = reader.get_label()?.to_str()?;
    Ok(Hello {
        protocol_major: reader.get_protocol_major(),
        provider: reader.get_provider()?.to_str()?.to_string(),
        workspace: reader.get_workspace()?.to_str()?.to_string(),
        workspace_root: reader.get_workspace_root()?.to_str()?.to_string(),
        generation: reader.get_generation()?.to_str()?.to_string(),
        boot_id,
        conn_seq: reader.get_conn_seq(),
        profile,
        max_concurrent_ops: reader.get_max_concurrent_ops(),
        confinement_backend: reader.get_confinement_backend()?.to_str()?.to_string(),
        label: (!label_str.is_empty()).then(|| label_str.to_string()),
    })
}

fn write_run_kaish_request(
    mut builder: kaishd_capnp::run_kaish_request::Builder<'_>,
    req: &RunKaishRequest,
) {
    builder.set_op_id(&req.op_id);
    builder.set_workspace(&req.workspace);
    builder.set_generation(&req.generation);
    builder.set_cwd(&req.cwd);
    builder.set_program(&req.program);
    match &req.stdin {
        None => builder.reborrow().get_stdin().set_none(()),
        Some(bytes) => builder.reborrow().get_stdin().set_bytes(bytes),
    }
    let mut env_list = builder.reborrow().init_env(req.env.len() as u32);
    for (i, ev) in req.env.iter().enumerate() {
        let mut entry = env_list.reborrow().get(i as u32);
        entry.set_name(&ev.name);
        entry.set_value(&ev.value);
    }
    builder.set_timeout_ms(req.timeout_ms);
    builder.set_output_limit_bytes(req.output_limit_bytes);
    builder.set_read_only(req.read_only);
    builder.set_background(req.background);
}

fn write_commit_request(mut builder: kaishd_capnp::commit_request::Builder<'_>, request: &CommitRequest) {
    write_run_kaish_request(builder.reborrow().init_run(), &request.run);
    let mut dirs = builder.reborrow().init_dirs(request.dirs.len() as u32);
    for (i, dir) in request.dirs.iter().enumerate() {
        dirs.set(i as u32, dir.as_str());
    }
    let mut messages = builder.init_messages(request.messages.len() as u32);
    for (i, message) in request.messages.iter().enumerate() {
        messages.set(i as u32, message.as_str());
    }
}

fn guarded_commit_unsupported() -> RunError {
    RunError::Unavailable("provider does not support guarded commits; upgrade the provider and send the command again".into())
}

fn guarded_commit_stream_closed() -> RunError {
    RunError::StreamClosed("guarded commit reply unavailable; outcome unknown".into())
}

fn invalid_guarded_commit_reply() -> capnp::Error {
    capnp::Error::failed("invalid or oversized guarded commit reply".into())
}

fn read_inspect_commit_reply(reader: kaishd_capnp::inspect_commit_reply::Reader<'_>) -> capnp::Result<InspectCommitReply> {
    match reader.which()? {
        kaishd_capnp::inspect_commit_reply::Inspected(evidence) => {
            let r = evidence?;
            let fingerprint = r.get_fingerprint()?;
            let fingerprint = CommitFingerprint {
                version: fingerprint.get_version(),
                digest: fingerprint.get_digest()?.try_into().map_err(|_| invalid_guarded_commit_reply())?,
            };
            fingerprint.validate().map_err(|_| invalid_guarded_commit_reply())?;
            let added = read_commit_text(r.get_added()?, MAX_COMMIT_ADDED_BYTES)?;
            let message = read_commit_text(r.get_message()?, MAX_COMMIT_MESSAGE_BYTES)?;
            let remotes = read_commit_text(r.get_remotes()?, MAX_COMMIT_REMOTES_BYTES)?;
            let author_email = read_commit_text(r.get_author_email()?, MAX_COMMIT_EMAIL_BYTES)?;
            let committer_email = read_commit_text(r.get_committer_email()?, MAX_COMMIT_EMAIL_BYTES)?;
            let evidence = CommitEvidence {
                fingerprint, added: added.into(), message: message.into(), remotes: remotes.into(),
                author_email: author_email.into(), committer_email: committer_email.into(),
            };
            evidence.validate().map_err(|_| invalid_guarded_commit_reply())?;
            Ok(InspectCommitReply::Inspected(evidence))
        }
        kaishd_capnp::inspect_commit_reply::Rejected(reject) if reader.has_rejected() => {
            Ok(InspectCommitReply::Rejected(read_guarded_reject(reject?, true)))
        }
        _ => Err(invalid_guarded_commit_reply()),
    }
}

fn read_commit_text(text: capnp::text::Reader<'_>, max: usize) -> capnp::Result<&str> {
    if text.len() > max {
        return Err(invalid_guarded_commit_reply());
    }
    let text = text.to_str().map_err(|_| invalid_guarded_commit_reply())?;
    if text.contains('\0') {
        return Err(invalid_guarded_commit_reply());
    }
    Ok(text)
}

fn read_guarded_run_reply(reader: kaishd_capnp::run_kaish_reply::Reader<'_>) -> capnp::Result<RunKaishReply> {
    match reader.which()? {
        kaishd_capnp::run_kaish_reply::Completed(outcome) if reader.has_completed() => {
            let outcome = outcome?;
            let payload = outcome.get_stdout()?.len() + outcome.get_stderr()?.len() + outcome.get_data_json()?.len();
            if payload > MAX_OUTCOME_PAYLOAD_BYTES || outcome.get_termination().is_err() {
                return Err(invalid_guarded_commit_reply());
            }
            read_commit_text(outcome.get_cwd()?, MAX_COMMIT_CWD_BYTES)?;
            read_commit_text(outcome.get_content_type()?, 1024)?;
            read_commit_text(outcome.get_source_head()?, 128)?;
            Ok(RunKaishReply::Completed(read_outcome(outcome)?))
        }
        kaishd_capnp::run_kaish_reply::Rejected(reject) if reader.has_rejected() => {
            Ok(RunKaishReply::Rejected(read_guarded_reject(reject?, false)))
        }
        _ => Err(invalid_guarded_commit_reply()),
    }
}

fn read_guarded_reject(reader: kaishd_capnp::reject::Reader<'_>, inspection: bool) -> Reject {
    let reason = read_reject_reason(reader);
    Reject { reason, message: reason.guarded_commit_message(inspection).into() }
}

fn read_reject_reason(reader: kaishd_capnp::reject::Reader<'_>) -> RejectReason {
    match reader.get_reason() {
        Ok(kaishd_capnp::RejectReason::Busy) => RejectReason::Busy,
        Ok(kaishd_capnp::RejectReason::PolicyDenied) => RejectReason::PolicyDenied,
        Ok(kaishd_capnp::RejectReason::WorkspaceMismatch) => RejectReason::WorkspaceMismatch,
        Ok(kaishd_capnp::RejectReason::InvalidCwd) => RejectReason::InvalidCwd,
        Ok(kaishd_capnp::RejectReason::InvalidProgram) => RejectReason::InvalidProgram,
        Ok(kaishd_capnp::RejectReason::StaleAnchor) => RejectReason::StaleAnchor,
        // Forward-compat fallback for newer enum variants.
        Err(capnp::NotInSchema(_)) => RejectReason::PolicyDenied,
    }
}

fn read_reject(reader: kaishd_capnp::reject::Reader<'_>) -> capnp::Result<Reject> {
    Ok(Reject {
        reason: read_reject_reason(reader),
        message: reader.get_message()?.to_str()?.to_string(),
    })
}

fn read_outcome(reader: kaishd_capnp::run_outcome::Reader<'_>) -> capnp::Result<RunOutcome> {
    let termination = match reader.get_termination() {
        Ok(kaishd_capnp::Termination::Normal) => Termination::Normal,
        Ok(kaishd_capnp::Termination::TimedOut) => Termination::TimedOut,
        Ok(kaishd_capnp::Termination::Canceled) => Termination::Canceled,
        Err(capnp::NotInSchema(_)) => Termination::Normal,
    };
    let data_str = reader.get_data_json()?.to_str()?;
    let content_str = reader.get_content_type()?.to_str()?;
    let head_str = reader.get_source_head()?.to_str()?;
    Ok(RunOutcome {
        exit_code: reader.get_exit_code(),
        termination,
        stdout: reader.get_stdout()?.to_vec(),
        stderr: reader.get_stderr()?.to_vec(),
        data_json: (!data_str.is_empty()).then(|| data_str.to_string()),
        content_type: (!content_str.is_empty()).then(|| content_str.to_string()),
        cwd: reader.get_cwd()?.to_str()?.to_string(),
        truncated: reader.get_truncated(),
        duration_us: reader.get_duration_us(),
        source_head: (!head_str.is_empty()).then(|| head_str.to_string()),
    })
}

fn read_run_kaish_reply(
    reader: kaishd_capnp::run_kaish_reply::Reader<'_>,
) -> capnp::Result<RunKaishReply> {
    match reader.which()? {
        kaishd_capnp::run_kaish_reply::Completed(res) => {
            Ok(RunKaishReply::Completed(read_outcome(res?)?))
        }
        kaishd_capnp::run_kaish_reply::Rejected(res) => {
            Ok(RunKaishReply::Rejected(read_reject(res?)?))
        }
    }
}

fn read_op_status(reader: kaishd_capnp::op_status::Reader<'_>) -> capnp::Result<OpStatus> {
    let op_id = reader.get_op_id()?.to_str()?.to_string();
    let state = match reader.get_state().which()? {
        kaishd_capnp::op_status::state::Running(()) => OpStatusState::Running,
        kaishd_capnp::op_status::state::Completed(res) => {
            OpStatusState::Completed(read_outcome(res?)?)
        }
        kaishd_capnp::op_status::state::Rejected(res) => {
            OpStatusState::Rejected(read_reject(res?)?)
        }
        kaishd_capnp::op_status::state::Unknown(()) => OpStatusState::Unknown,
    };
    Ok(OpStatus { op_id, state })
}

fn write_file_read_request(
    mut builder: kaishd_capnp::file_read_request::Builder<'_>,
    req: &FileReadRequest,
) {
    builder.set_workspace(&req.workspace);
    builder.set_generation(&req.generation);
    builder.set_cwd(&req.cwd);
    builder.set_path(&req.path);
    builder.set_offset(req.offset);
    builder.set_limit(req.limit);
}

fn read_file_read_reply(
    reader: kaishd_capnp::file_read_reply::Reader<'_>,
) -> capnp::Result<FileReadReply> {
    match reader.which()? {
        kaishd_capnp::file_read_reply::Ok(res) => {
            let r = res?;
            Ok(FileReadReply::Ok(FileReadOutcome {
                content: r.get_content()?.to_str()?.to_string(),
                total_lines: r.get_total_lines(),
                shown_from: r.get_shown_from(),
                shown_to: r.get_shown_to(),
                truncated: r.get_truncated(),
                path: r.get_path()?.to_str()?.to_string(),
            }))
        }
        kaishd_capnp::file_read_reply::Rejected(res) => {
            Ok(FileReadReply::Rejected(read_reject(res?)?))
        }
    }
}

fn write_file_edit_request(
    mut builder: kaishd_capnp::file_edit_request::Builder<'_>,
    req: &FileEditRequest,
) {
    builder.set_workspace(&req.workspace);
    builder.set_generation(&req.generation);
    builder.set_cwd(&req.cwd);
    builder.set_path(&req.path);
    match &req.mode {
        FileEditMode::OldString {
            old_string,
            replace_all,
        } => {
            let mut m = builder.reborrow().get_mode().init_old_string();
            m.set_old_string(old_string);
            m.set_replace_all(*replace_all);
        }
        FileEditMode::Anchor { anchor } => {
            let mut m = builder.reborrow().get_mode().init_anchor();
            m.set_anchor(anchor);
        }
    }
    builder.set_new_string(&req.new_string);
}

fn read_file_edit_reply(
    reader: kaishd_capnp::file_edit_reply::Reader<'_>,
) -> capnp::Result<FileEditReply> {
    match reader.which()? {
        kaishd_capnp::file_edit_reply::Ok(res) => {
            let r = res?;
            Ok(FileEditReply::Ok(FileEditOutcome {
                message: r.get_message()?.to_str()?.to_string(),
                path: r.get_path()?.to_str()?.to_string(),
                lines_changed: r.get_lines_changed(),
            }))
        }
        kaishd_capnp::file_edit_reply::Rejected(res) => {
            Ok(FileEditReply::Rejected(read_reject(res?)?))
        }
    }
}

fn write_file_write_request(
    mut builder: kaishd_capnp::file_write_request::Builder<'_>,
    req: &FileWriteRequest,
) {
    builder.set_workspace(&req.workspace);
    builder.set_generation(&req.generation);
    builder.set_cwd(&req.cwd);
    builder.set_path(&req.path);
    builder.set_content(&req.content);
}

fn read_file_write_reply(
    reader: kaishd_capnp::file_write_reply::Reader<'_>,
) -> capnp::Result<FileWriteReply> {
    match reader.which()? {
        kaishd_capnp::file_write_reply::Ok(res) => {
            let r = res?;
            Ok(FileWriteReply::Ok(FileWriteOutcome {
                bytes_written: r.get_bytes_written(),
                path: r.get_path()?.to_str()?.to_string(),
            }))
        }
        kaishd_capnp::file_write_reply::Rejected(res) => {
            Ok(FileWriteReply::Rejected(read_reject(res?)?))
        }
    }
}

fn write_read_artifact_request(
    mut builder: kaishd_capnp::read_artifact_request::Builder<'_>,
    req: &ReadArtifactRequest,
) {
    builder.set_workspace(&req.workspace);
    builder.set_generation(&req.generation);
    builder.set_cwd(&req.cwd);
    builder.set_path(&req.path);
    builder.set_offset(req.offset);
    builder.set_max_bytes(req.max_bytes);
}

fn read_artifact_reply(
    reader: kaishd_capnp::read_artifact_reply::Reader<'_>,
) -> capnp::Result<ReadArtifactReply> {
    match reader.which()? {
        kaishd_capnp::read_artifact_reply::Ok(res) => {
            let r = res?;
            Ok(ReadArtifactReply::Ok(ReadArtifactOutcome {
                data: r.get_data()?.to_vec(),
                total_bytes: r.get_total_bytes(),
                eof: r.get_eof(),
                path: r.get_path()?.to_str()?.to_string(),
            }))
        }
        kaishd_capnp::read_artifact_reply::Rejected(res) => {
            Ok(ReadArtifactReply::Rejected(read_reject(res?)?))
        }
    }
}
