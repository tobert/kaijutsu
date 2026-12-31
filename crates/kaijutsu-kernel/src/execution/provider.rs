//! Durable execution identity vs live provider connections.
//!
//! `Binding` is persisted on a context (`context_execution`). Live connections
//! carry `boot_id`, monotonic `conn_seq`, and a server-side `attach_id` so:
//! - stale socket teardown never evicts a newer attachment (`detach` checks `attach_id`),
//! - same-`boot_id` reconnect with higher `conn_seq` displaces the stale socket and
//!   recovers in-flight ops via `awaitOp`/`queryStatus`,
//! - different-`boot_id` reconnect probes the existing connection with `ping` first,
//!   refusing split-brain newcomers while live and CAS-displacing dead peers (marking
//!   prior in-flight ops `StreamClosed` / `Unknown` without re-running them).

use std::collections::HashMap;
use std::time::Duration;

use kaijutsu_types::kaishd::{
    CommitFingerprint, CommitRequest, InspectCommitReply,
    FileEditReply, FileEditRequest, FileReadReply, FileReadRequest, FileWriteReply,
    FileWriteRequest, Hello, MAX_ARTIFACT_CHUNK_BYTES, MAX_ARTIFACT_STAGE_BYTES,
    MAX_QUERY_STATUS_BATCH, OpStatus, OpStatusState, Profile, ReadArtifactReply, Reject,
    ReadArtifactRequest, RunKaishReply, RunKaishRequest, valid_label, valid_provider_label,
};
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Durable provider binding stored on a context in `context_execution`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Binding {
    pub provider: String,
    pub workspace: String,
    pub generation: String,
    pub fingerprint: String,
}

/// Live runtime metadata for an attached `kaijutsu-kaishd` session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInfo {
    pub binding: Binding,
    pub workspace_root: String,
    pub boot_id: [u8; 16],
    pub conn_seq: u64,
    pub profile: Profile,
    pub max_concurrent_ops: u32,
    pub confinement_backend: String,
    pub label: Option<String>,
    pub attach_id: u64,
}

/// `Send` commands dispatched from the kernel registry to the server's `!Send`
/// Cap'n Proto `LocalSet` bridge for one connected provider.
#[derive(Debug)]
pub enum ProviderCommand {
    Ping {
        reply: oneshot::Sender<Result<(), String>>,
    },
    RunKaish {
        request: RunKaishRequest,
        reply: oneshot::Sender<Result<RunKaishReply, String>>,
    },
    InspectCommit {
        request: CommitRequest,
        reply: oneshot::Sender<Result<InspectCommitReply, RunError>>,
    },
    RunGuardedCommit {
        request: CommitRequest,
        expected_fingerprint: CommitFingerprint,
        reply: oneshot::Sender<Result<RunKaishReply, RunError>>,
    },
    QueryStatus {
        op_ids: Vec<String>,
        reply: oneshot::Sender<Result<Vec<OpStatus>, String>>,
    },
    Cancel {
        op_id: String,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    AwaitOp {
        op_id: String,
        reply: oneshot::Sender<Result<OpStatus, String>>,
    },
    FileRead {
        request: FileReadRequest,
        reply: oneshot::Sender<Result<FileReadReply, String>>,
    },
    FileEdit {
        request: FileEditRequest,
        reply: oneshot::Sender<Result<FileEditReply, String>>,
    },
    FileWrite {
        request: FileWriteRequest,
        reply: oneshot::Sender<Result<FileWriteReply, String>>,
    },
    ReadArtifact {
        request: ReadArtifactRequest,
        reply: oneshot::Sender<Result<ReadArtifactReply, String>>,
    },
}

/// Failure modes for a remote execution call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// Pre-dispatch refusal (offline, generation mismatch, or invalid request).
    /// Nothing ran on the provider (`ShellStatus::Rejected`).
    Unavailable(String),
    /// Dispatched to the provider, then lost across disconnect / crash-restart /
    /// revocation before an outcome arrived (`ShellStatus::StreamClosed`).
    StreamClosed(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) | Self::StreamClosed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RunError {}

#[derive(Clone, Debug)]
enum ProviderEvent {
    /// Same `boot_id` reconnected with a higher `conn_seq` and new `attach_id`.
    Reconnected {
        provider: String,
        boot_id: [u8; 16],
        attach_id: u64,
    },
    /// Different `boot_id` replaced the provider after a crash/restart.
    Restarted {
        provider: String,
    },
    /// Provider key was revoked or session terminated terminally (do not wait for bounce).
    Revoked {
        provider: String,
    },
}

/// Live heartbeat snapshot for one connected remote `kaijutsu-kaishd` node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteNodeHeartbeat {
    pub provider: String,
    pub label: Option<String>,
    pub workspace: String,
    pub confinement_backend: String,
    pub max_concurrent_ops: u32,
    pub connected_at_ms: u64,
    pub last_heartbeat_ms: u64,
    pub last_rtt_ms: Option<u64>,
    pub healthy: bool,
}

struct SessionEntry {
    info: ProviderInfo,
    tx: mpsc::Sender<ProviderCommand>,
    connected_at_ms: u64,
    last_heartbeat_ms: u64,
    last_rtt_ms: Option<u64>,
    healthy: bool,
}

struct LastDetached {
    boot_id: [u8; 16],
    revoked: bool,
}

struct ExportBaseline {
    root: String,
    profile: Profile,
}

struct RegistryInner {
    next_attach_id: u64,
    sessions: HashMap<String, SessionEntry>,
    last_detached: HashMap<String, LastDetached>,
    // Keep the first accepted configuration even after detach or another generation's attachment.
    accepted_exports: HashMap<Binding, ExportBaseline>,
}

impl Default for RegistryInner {
    fn default() -> Self {
        Self {
            next_attach_id: 0,
            sessions: HashMap::new(),
            last_detached: HashMap::new(),
            accepted_exports: HashMap::new(),
        }
    }
}

/// Callback invoked when a provider reconnects (same `boot_id` or new `boot_id`)
/// so higher-level coordinators (`ShellOperationRegistry`) can reconcile
/// durable background operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileNotice {
    BounceReconnected {
        binding: Binding,
        boot_id: [u8; 16],
        attach_id: u64,
    },
    CrashRestarted {
        binding: Binding,
        old_boot_id: [u8; 16],
        new_boot_id: [u8; 16],
    },
}

pub struct Registry {
    inner: Mutex<RegistryInner>,
    events: broadcast::Sender<ProviderEvent>,
    reconcile: broadcast::Sender<ReconcileNotice>,
    probe_timeout: Duration,
    bounce_grace: Duration,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        let (reconcile, _) = broadcast::channel(64);
        Self {
            inner: Mutex::new(RegistryInner::default()),
            events,
            reconcile,
            probe_timeout: Duration::from_secs(3),
            bounce_grace: Duration::from_secs(3),
        }
    }

    /// Construct with custom timeouts (useful in unit and wire tests).
    pub fn with_timeouts(probe_timeout: Duration, bounce_grace: Duration) -> Self {
        let (events, _) = broadcast::channel(64);
        let (reconcile, _) = broadcast::channel(64);
        Self {
            inner: Mutex::new(RegistryInner::default()),
            events,
            reconcile,
            probe_timeout,
            bounce_grace,
        }
    }

    /// Subscribe to provider bounce / crash-restart reconciliation notices.
    pub fn subscribe_reconcile(&self) -> broadcast::Receiver<ReconcileNotice> {
        self.reconcile.subscribe()
    }

    /// Register a connecting `kaijutsu-kaishd` provider after SSH authentication.
    ///
    /// Handles:
    /// - Initial attachment
    /// - Same-`boot_id` bounce displacement (requires strict `conn_seq > current.conn_seq`)
    /// - Different-`boot_id` split-brain check (async `ping` probe outside the lock,
    ///   then CAS displacement on `probed_attach_id`)
    pub async fn register(
        &self,
        fingerprint: String,
        hello: Hello,
    ) -> Result<(ProviderInfo, mpsc::Receiver<ProviderCommand>), String> {
        validate_hello(&fingerprint, &hello)?;

        let new_binding = Binding {
            provider: hello.provider.clone(),
            workspace: hello.workspace.clone(),
            generation: hello.generation.clone(),
            fingerprint,
        };

        // Fast path or decision under the lock.
        enum Action {
            Admitted(ProviderInfo, mpsc::Receiver<ProviderCommand>, Option<ReconcileNotice>),
            ProbeExisting {
                tx: mpsc::Sender<ProviderCommand>,
                probed_attach_id: u64,
                old_boot_id: [u8; 16],
            },
        }

        let action = {
            let mut inner = self.inner.lock();
            // Prune closed channel entry if present.
            let stale_closed = inner
                .sessions
                .get(&new_binding.provider)
                .is_some_and(|e| e.tx.is_closed());
            if stale_closed {
                if let Some(old) = inner.sessions.remove(&new_binding.provider) {
                    inner.last_detached.insert(
                        new_binding.provider.clone(),
                        LastDetached {
                            boot_id: old.info.boot_id,
                            revoked: false,
                        },
                    );
                }
            }

            if let Some(existing) = inner.sessions.get(&new_binding.provider) {
                if existing.info.boot_id == hello.boot_id {
                    // Same daemon process reconnecting across a network bounce.
                    if hello.conn_seq <= existing.info.conn_seq {
                        return Err(format!(
                            "stale conn_seq {} for existing boot_id (current {})",
                            hello.conn_seq, existing.info.conn_seq
                        ));
                    }
                    if existing.info.binding.workspace != new_binding.workspace
                        || existing.info.binding.generation != new_binding.generation
                    {
                        return Err("same boot_id cannot change workspace or generation".into());
                    }
                    let (info, rx) = insert_session(&mut inner, new_binding.clone(), &hello)?;
                    let notice = ReconcileNotice::BounceReconnected {
                        binding: info.binding.clone(),
                        boot_id: info.boot_id,
                        attach_id: info.attach_id,
                    };
                    let _ = self.events.send(ProviderEvent::Reconnected {
                        provider: info.binding.provider.clone(),
                        boot_id: info.boot_id,
                        attach_id: info.attach_id,
                    });
                    Action::Admitted(info, rx, Some(notice))
                } else {
                    // Different boot_id while an attachment exists: probe outside the lock.
                    Action::ProbeExisting {
                        tx: existing.tx.clone(),
                        probed_attach_id: existing.info.attach_id,
                        old_boot_id: existing.info.boot_id,
                    }
                }
            } else {
                // No currently connected session. Check if a prior session detached recently.
                let (info, rx) = insert_session(&mut inner, new_binding.clone(), &hello)?;
                let prior = inner.last_detached.remove(&info.binding.provider);
                let notice = match prior {
                    Some(prev) if prev.boot_id == info.boot_id => {
                        let _ = self.events.send(ProviderEvent::Reconnected {
                            provider: info.binding.provider.clone(),
                            boot_id: info.boot_id,
                            attach_id: info.attach_id,
                        });
                        Some(ReconcileNotice::BounceReconnected {
                            binding: info.binding.clone(),
                            boot_id: info.boot_id,
                            attach_id: info.attach_id,
                        })
                    }
                    Some(prev) => {
                        let _ = self.events.send(ProviderEvent::Restarted {
                            provider: info.binding.provider.clone(),
                        });
                        Some(ReconcileNotice::CrashRestarted {
                            binding: info.binding.clone(),
                            old_boot_id: prev.boot_id,
                            new_boot_id: info.boot_id,
                        })
                    }
                    None => None,
                };
                Action::Admitted(info, rx, notice)
            }
        };

        match action {
            Action::Admitted(info, rx, notice) => {
                if let Some(n) = notice {
                    let _ = self.reconcile.send(n);
                }
                Ok((info, rx))
            }
            Action::ProbeExisting {
                tx,
                probed_attach_id,
                old_boot_id,
            } => {
                // Probe outside the lock to avoid split-brain.
                let alive = probe_alive(&tx, self.probe_timeout).await;
                if alive {
                    return Err(
                        "split-brain refused: existing provider boot_id still answered ping".into(),
                    );
                }

                // Re-acquire lock and CAS on `probed_attach_id`.
                let mut inner = self.inner.lock();
                if let Some(current) = inner.sessions.get(&new_binding.provider) {
                    if current.info.attach_id != probed_attach_id {
                        return Err(
                            "registration raced with newer provider attachment".into(),
                        );
                    }
                }
                let (info, rx) = insert_session(&mut inner, new_binding, &hello)?;
                inner.last_detached.remove(&info.binding.provider);
                drop(inner);

                let _ = self.events.send(ProviderEvent::Restarted {
                    provider: info.binding.provider.clone(),
                });
                let _ = self.reconcile.send(ReconcileNotice::CrashRestarted {
                    binding: info.binding.clone(),
                    old_boot_id,
                    new_boot_id: info.boot_id,
                });
                Ok((info, rx))
            }
        }
    }

    /// Detach a session ONLY if it still holds `attach_id`.
    /// Stale teardown from a displaced socket can never evict a newer session.
    pub fn detach(&self, provider: &str, attach_id: u64, revoked: bool) -> bool {
        let mut inner = self.inner.lock();
        let matches = inner
            .sessions
            .get(provider)
            .is_some_and(|e| e.info.attach_id == attach_id);
        if !matches {
            return false;
        }
        if let Some(removed) = inner.sessions.remove(provider) {
            inner.last_detached.insert(
                provider.to_string(),
                LastDetached {
                    boot_id: removed.info.boot_id,
                    revoked,
                },
            );
            if revoked {
                let _ = self.events.send(ProviderEvent::Revoked {
                    provider: provider.to_string(),
                });
            }
        }
        true
    }

    /// Resolve a connected provider by exact fingerprint OR unique friendly operator
    /// label (e.g. `build/linux`) plus workspace label. Always returns a durable
    /// `Binding` storing the stable provider fingerprint.
    pub fn resolve(&self, provider_or_label: &str, workspace: &str) -> Result<Binding, String> {
        let inner = self.inner.lock();
        if let Some(e) = inner
            .sessions
            .get(provider_or_label)
            .filter(|e| e.info.binding.workspace == workspace && !e.tx.is_closed())
        {
            return Ok(e.info.binding.clone());
        }
        let matches: Vec<&SessionEntry> = inner
            .sessions
            .values()
            .filter(|e| {
                !e.tx.is_closed()
                    && e.info.binding.workspace == workspace
                    && e.info.label.as_deref() == Some(provider_or_label)
            })
            .collect();
        match matches.as_slice() {
            [only] => Ok(only.info.binding.clone()),
            [] => Err("execution environment unavailable".into()),
            _ => Err(format!(
                "provider label '{provider_or_label}' is ambiguous across multiple connected providers; pass the SSH key fingerprint"
            )),
        }
    }

    /// Full live metadata for a connected provider matching `(provider, workspace)`.
    pub fn info_for(&self, provider: &str, workspace: &str) -> Option<ProviderInfo> {
        let inner = self.inner.lock();
        inner
            .sessions
            .get(provider)
            .filter(|e| e.info.binding.workspace == workspace && !e.tx.is_closed())
            .map(|e| e.info.clone())
    }

    /// Full live metadata for a specific durable binding (must match generation too).
    pub fn info_for_binding(&self, binding: &Binding) -> Option<ProviderInfo> {
        let inner = self.inner.lock();
        inner
            .sessions
            .get(&binding.provider)
            .filter(|e| e.info.binding == *binding && !e.tx.is_closed())
            .map(|e| e.info.clone())
    }

    pub fn available(&self, binding: &Binding) -> bool {
        self.info_for_binding(binding).is_some()
    }

    /// Check the pinned export and initial directory on the provider before placement.
    /// Call without the database lock. This is not an admission check or a lease;
    /// callers still recheck project admission and revision before committing.
    pub(crate) async fn validate_project_cwd(
        &self,
        binding: &Binding,
        accepted_root: &str,
        accepted_profile: Profile,
        start_rel_cwd: &str,
    ) -> Result<(), String> {
        let cwd = kaijutsu_types::kaishd::normalize_rel_cwd(start_rel_cwd)?;
        let info = self.info_for_binding(binding)
            .ok_or_else(|| "project export unavailable or generation mismatch".to_string())?;
        if info.workspace_root != accepted_root || info.profile != accepted_profile {
            return Err("project export root or profile no longer matches the accepted configuration".into());
        }

        // The registry admits only that root and profile for this exact binding.
        // The daemon checks cwd against its mounts before running the fixed builtin.
        let request = RunKaishRequest {
            op_id: uuid::Uuid::now_v7().to_string(),
            workspace: binding.workspace.clone(),
            generation: binding.generation.clone(),
            cwd: cwd.clone(),
            program: "pwd".into(),
            stdin: None,
            env: Vec::new(),
            timeout_ms: 2_000,
            output_limit_bytes: 4_096,
            read_only: true,
            background: false,
        };
        let reply = tokio::time::timeout(Duration::from_secs(3), self.run_kaish(binding, request))
            .await
            .map_err(|_| "project directory validation timed out".to_string())?
            .map_err(|err| format!("could not validate project directory: {err}"))?;
        match reply {
            RunKaishReply::Completed(outcome) if outcome.exit_code == 0
                && outcome.termination == kaijutsu_types::kaishd::Termination::Normal
                && outcome.cwd == cwd => Ok(()),
            RunKaishReply::Completed(_) => Err("provider did not confirm the project directory".into()),
            RunKaishReply::Rejected(reject) => Err(format!("provider refused the project directory: {}", reject.message)),
        }
    }

    /// Record a keepalive ping result for an attached `kaijutsu-kaishd` provider.
    pub fn record_heartbeat(&self, provider: &str, attach_id: u64, rtt_ms: Option<u64>, ok: bool) {
        let now = kaijutsu_types::now_millis();
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.sessions.get_mut(provider)
            && entry.info.attach_id == attach_id
        {
            entry.healthy = ok;
            if ok {
                entry.last_heartbeat_ms = now;
                entry.last_rtt_ms = rtt_ms;
            }
        }
    }

    /// Snapshot live remote `kaijutsu-kaishd` node heartbeats (distinct from local cgroups).
    pub fn snapshot_heartbeats(&self) -> Vec<RemoteNodeHeartbeat> {
        let inner = self.inner.lock();
        let mut out: Vec<RemoteNodeHeartbeat> = inner
            .sessions
            .values()
            .filter(|e| !e.tx.is_closed())
            .map(|e| RemoteNodeHeartbeat {
                provider: e.info.binding.provider.clone(),
                label: e.info.label.clone(),
                workspace: e.info.binding.workspace.clone(),
                confinement_backend: e.info.confinement_backend.clone(),
                max_concurrent_ops: e.info.max_concurrent_ops,
                connected_at_ms: e.connected_at_ms,
                last_heartbeat_ms: e.last_heartbeat_ms,
                last_rtt_ms: e.last_rtt_ms,
                healthy: e.healthy,
            })
            .collect();
        out.sort_by(|a, b| a.provider.cmp(&b.provider));
        out
    }

    /// Snapshot current `(ProviderInfo, tx)` for a matching binding.
    fn lookup_sender(&self, binding: &Binding) -> Option<(ProviderInfo, mpsc::Sender<ProviderCommand>)> {
        let inner = self.inner.lock();
        inner
            .sessions
            .get(&binding.provider)
            .filter(|e| e.info.binding == *binding && !e.tx.is_closed())
            .map(|e| (e.info.clone(), e.tx.clone()))
    }

    /// Execute a kaish program on the bound provider, surviving same-`boot_id`
    /// network bounces via `awaitOp` and reporting crash-restarts / lost streams
    /// as `RunError::StreamClosed`.
    ///
    /// Dropping the returned future early triggers a best-effort `Cancel` on
    /// the provider so remote op slots do not leak on `kj interrupt` or timeout.
    pub async fn run_kaish(
        &self,
        binding: &Binding,
        request: RunKaishRequest,
    ) -> Result<RunKaishReply, RunError> {
        self.queue_kaish(binding, request, None)?.await
    }

    /// Enqueue before returning so the caller can order a launch against
    /// revocation. Only the reply and bounce recovery need an async wait.
    pub(crate) fn queue_kaish<'a>(
        &'a self,
        binding: &Binding,
        request: RunKaishRequest,
        expected: Option<(&str, Profile)>,
    ) -> Result<impl Future<Output = Result<RunKaishReply, RunError>> + use<'a>, RunError> {
        let events_rx = self.events.subscribe();
        let op_id = request.op_id.clone();
        let (info, reply_rx) = self.queue_command(binding, expected, None, |reply| {
            ProviderCommand::RunKaish { request, reply }
        })?;
        let cancel_guard = CancelOnDrop { registry: self, binding: binding.clone(), op_id, boot_id: None, armed: true };
        let reply = async move {
            reply_rx.await
                .map_err(|_| RunError::StreamClosed("operation connection closed".into()))?
                .map_err(RunError::StreamClosed)
        };
        Ok(self.receive_kaish(info, events_rx, reply, cancel_guard))
    }

    /// Queue ephemeral inspection and pin the boot that produced the evidence.
    pub(crate) fn queue_inspect_commit(
        &self,
        binding: &Binding,
        request: CommitRequest,
        expected: Option<(&str, Profile)>,
    ) -> Result<([u8; 16], impl Future<Output = Result<InspectCommitReply, RunError>> + use<>), RunError> {
        request.validate().map_err(RunError::Unavailable)?;
        let (info, reply_rx) = self.queue_command(binding, expected, None, |reply| {
            ProviderCommand::InspectCommit { request, reply }
        })?;
        Ok((info.boot_id, async move {
            let mut result = tokio::time::timeout(Duration::from_secs(15), reply_rx)
                .await
                .map_err(|_| RunError::Unavailable("guarded commit inspection timed out".into()))?
                .map_err(|_| RunError::Unavailable("provider disconnected during guarded commit inspection".into()))??;
            match &mut result {
                InspectCommitReply::Inspected(evidence) => evidence.validate().map_err(RunError::Unavailable)?,
                InspectCommitReply::Rejected(reject) => reject.message = reject.reason.guarded_commit_message(true).into(),
            }
            Ok(result)
        }))
    }

    pub(crate) fn queue_guarded_commit<'a>(
        &'a self,
        binding: &Binding,
        request: CommitRequest,
        expected: Option<(&str, Profile)>,
        boot_id: [u8; 16],
        fingerprint: CommitFingerprint,
    ) -> Result<impl Future<Output = Result<RunKaishReply, RunError>> + use<'a>, RunError> {
        request.validate().map_err(RunError::Unavailable)?;
        fingerprint.validate().map_err(RunError::Unavailable)?;
        let events_rx = self.events.subscribe();
        let op_id = request.run.op_id.clone();
        let (info, reply_rx) = self.queue_command(binding, expected, Some(boot_id), |reply| {
            ProviderCommand::RunGuardedCommit { request, expected_fingerprint: fingerprint, reply }
        })?;
        let cancel_guard = CancelOnDrop { registry: self, binding: binding.clone(), op_id, boot_id: Some(boot_id), armed: true };
        let reply = async move {
            reply_rx.await.map_err(|_| RunError::StreamClosed("guarded commit connection closed".into()))?
        };
        Ok(self.receive_kaish(info, events_rx, reply, cancel_guard))
    }

    fn queue_command<T>(
        &self,
        binding: &Binding,
        expected: Option<(&str, Profile)>,
        boot_id: Option<[u8; 16]>,
        command: impl FnOnce(oneshot::Sender<T>) -> ProviderCommand,
    ) -> Result<(ProviderInfo, oneshot::Receiver<T>), RunError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let inner = self.inner.lock();
        let entry = inner.sessions.get(&binding.provider)
            .filter(|e| e.info.binding == *binding && !e.tx.is_closed())
            .ok_or_else(|| RunError::Unavailable("execution environment unavailable or generation mismatch".into()))?;
        if let Some((root, profile)) = expected
            && (entry.info.workspace_root != root || entry.info.profile != profile)
        {
            return Err(RunError::Unavailable("the execution provider no longer matches the project export".into()));
        }
        if boot_id.is_some_and(|boot| boot != entry.info.boot_id) {
            return Err(RunError::Unavailable("provider restarted since commit inspection; send the command again".into()));
        }
        entry.tx.try_send(command(reply_tx))
            .map_err(|_| RunError::Unavailable("execution provider unavailable or busy".into()))?;
        Ok((entry.info.clone(), reply_rx))
    }

    async fn receive_kaish(
        &self,
        info: ProviderInfo,
        mut events_rx: broadcast::Receiver<ProviderEvent>,
        reply: impl Future<Output = Result<RunKaishReply, RunError>>,
        mut cancel_guard: CancelOnDrop<'_>,
    ) -> Result<RunKaishReply, RunError> {
        let binding = &info.binding;
        let boot_id = info.boot_id;
        let op_id = cancel_guard.op_id.clone();
        let guarded = cancel_guard.boot_id.is_some();
        // Wait for direct reply from the original connection.
        match reply.await {
            Ok(mut reply) => {
                cancel_guard.disarm();
                if guarded && let RunKaishReply::Rejected(reject) = &mut reply {
                    redact_guarded_rejection(reject);
                }
                return Ok(reply);
            }
            Err(err @ RunError::Unavailable(_)) => {
                cancel_guard.disarm();
                return Err(err);
            }
            Err(transport_err) if !guarded => {
                tracing::debug!(
                    target: "kaishd",
                    op_id = %op_id,
                    error = %transport_err,
                    "run_kaish transport failed; checking bounce recovery"
                );
            }
            Err(_) => {}
        }

        // Connection dropped mid-flight. Attempt same-boot_id bounce recovery.
        // Loop because multiple bounces can happen while an op is still running.
        let mut last_attach = info.attach_id;
        loop {
            // 1. Check if a replacement session is already attached.
            if let Some((cur_info, cur_tx)) = self.lookup_sender(binding) {
                if cur_info.boot_id != boot_id {
                    cancel_guard.disarm();
                    return Err(RunError::StreamClosed(
                        "execution provider restarted (new boot_id); prior operation outcome unknown"
                            .into(),
                    ));
                }
                if cur_info.attach_id != last_attach {
                    last_attach = cur_info.attach_id;
                    match await_op_on(&cur_tx, &op_id, guarded).await {
                        Ok(OpStatusState::Completed(outcome)) => {
                            cancel_guard.disarm();
                            return Ok(RunKaishReply::Completed(outcome));
                        }
                        Ok(OpStatusState::Rejected(mut rej)) => {
                            cancel_guard.disarm();
                            if guarded {
                                redact_guarded_rejection(&mut rej);
                            }
                            return Ok(RunKaishReply::Rejected(rej));
                        }
                        Ok(OpStatusState::Unknown) => {
                            cancel_guard.disarm();
                            return Err(RunError::StreamClosed(
                                "operation outcome unknown on reconnected provider".into(),
                            ));
                        }
                        Ok(OpStatusState::Running) => {
                            // `awaitOp` should not return `Running`, but if a mock does, retry.
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            continue;
                        }
                        Err(_) => {
                            // Bounced again during awaitOp; re-enter wait loop.
                            continue;
                        }
                    }
                }
            }

            // 2. Check if already known revoked (fail fast without waiting bounce_grace).
            {
                let inner = self.inner.lock();
                if let Some(det) = inner.last_detached.get(&binding.provider) {
                    if det.revoked {
                        cancel_guard.disarm();
                        return Err(RunError::StreamClosed(
                            "execution provider key revoked; operation outcome unknown".into(),
                        ));
                    }
                    if det.boot_id != boot_id {
                        cancel_guard.disarm();
                        return Err(RunError::StreamClosed(
                            "execution provider restarted (new boot_id); prior operation outcome unknown"
                                .into(),
                        ));
                    }
                }
            }

            // 3. Wait up to `bounce_grace` for a Reconnected / Restarted / Revoked event.
            let wait_res = tokio::time::timeout(self.bounce_grace, async {
                loop {
                    match events_rx.recv().await {
                        Ok(ProviderEvent::Reconnected {
                            provider,
                            boot_id: new_boot,
                            attach_id,
                        }) if provider == binding.provider
                            && new_boot == boot_id
                            && attach_id != last_attach =>
                        {
                            return Ok(());
                        }
                        Ok(ProviderEvent::Restarted { provider, .. })
                            if provider == binding.provider =>
                        {
                            return Err(RunError::StreamClosed(
                                "execution provider restarted (new boot_id); prior operation outcome unknown".into(),
                            ));
                        }
                        Ok(ProviderEvent::Revoked { provider, .. })
                            if provider == binding.provider =>
                        {
                            return Err(RunError::StreamClosed(
                                "execution provider key revoked; operation outcome unknown".into(),
                            ));
                        }
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Lagged(_)) => return Ok(()),
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(RunError::StreamClosed(
                                "execution registry closed".into(),
                            ));
                        }
                    }
                }
            })
            .await;

            match wait_res {
                Ok(Ok(())) => continue, // Re-check current session at top of loop.
                Ok(Err(err)) => {
                    cancel_guard.disarm();
                    return Err(err);
                }
                Err(_) => {
                    cancel_guard.disarm();
                    return Err(RunError::StreamClosed(
                        "execution provider disconnected; operation outcome unknown".into(),
                    ));
                }
            }
        }
    }

    /// Best-effort remote cancellation for an active op.
    pub async fn cancel(&self, binding: &Binding, op_id: &str) -> Result<bool, String> {
        let (_, tx) = self
            .lookup_sender(binding)
            .ok_or_else(|| "execution environment unavailable".to_string())?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.try_send(ProviderCommand::Cancel {
            op_id: op_id.to_string(),
            reply: reply_tx,
        })
        .map_err(|_| "execution provider unavailable or busy".to_string())?;
        tokio::time::timeout(Duration::from_secs(5), reply_rx)
            .await
            .map_err(|_| "cancel request timed out".to_string())?
            .map_err(|_| "execution provider disconnected".to_string())?
    }

    /// Query status of operations in bounded batches (`MAX_QUERY_STATUS_BATCH`) so
    /// replies stay safely under Cap'n Proto `ReaderOptions::traversal_limit_in_words`.
    pub async fn query_status(
        &self,
        binding: &Binding,
        op_ids: &[String],
    ) -> Result<Vec<OpStatus>, String> {
        let (_, tx) = self
            .lookup_sender(binding)
            .ok_or_else(|| "execution environment unavailable".to_string())?;
        let mut out = Vec::with_capacity(op_ids.len());
        for chunk in op_ids.chunks(MAX_QUERY_STATUS_BATCH) {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.try_send(ProviderCommand::QueryStatus {
                op_ids: chunk.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| "execution provider unavailable or busy".to_string())?;
            let batch = tokio::time::timeout(Duration::from_secs(10), reply_rx)
                .await
                .map_err(|_| "query_status timed out".to_string())?
                .map_err(|_| "execution provider disconnected".to_string())??;
            out.extend(batch);
        }
        Ok(out)
    }

    /// Await a running or recently-finished op on the currently connected session.
    pub async fn await_op(&self, binding: &Binding, op_id: &str) -> Result<OpStatus, String> {
        let (_, tx) = self
            .lookup_sender(binding)
            .ok_or_else(|| "execution environment unavailable".to_string())?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.try_send(ProviderCommand::AwaitOp {
            op_id: op_id.to_string(),
            reply: reply_tx,
        })
        .map_err(|_| "execution provider unavailable or busy".to_string())?;
        reply_rx
            .await
            .map_err(|_| "execution provider disconnected".to_string())?
    }

    /// Typed host-local file read on the bound provider (never falls back locally).
    pub async fn file_read(
        &self,
        binding: &Binding,
        request: FileReadRequest,
    ) -> Result<FileReadReply, String> {
        self.queue_file_read(binding, request).await
    }

    /// Typed host-local anchored/substring file edit on the bound provider.
    pub async fn file_edit(
        &self,
        binding: &Binding,
        request: FileEditRequest,
    ) -> Result<FileEditReply, String> {
        self.queue_file_edit(binding, request).await
    }

    /// Typed host-local file write on the bound provider.
    pub async fn file_write(
        &self,
        binding: &Binding,
        request: FileWriteRequest,
    ) -> Result<FileWriteReply, String> {
        self.queue_file_write(binding, request).await
    }

    // Queue under the caller's live permission check; await only after releasing its lock.
    pub(crate) fn queue_file_read(
        &self,
        binding: &Binding,
        request: FileReadRequest,
    ) -> impl Future<Output = Result<FileReadReply, String>> + use<> {
        let queued = self.queue_file_command(binding, |reply| ProviderCommand::FileRead { request, reply });
        wait_file_reply(queued, "remote file read timed out")
    }

    pub(crate) fn queue_file_edit(
        &self,
        binding: &Binding,
        request: FileEditRequest,
    ) -> impl Future<Output = Result<FileEditReply, String>> + use<> {
        let queued = self.queue_file_command(binding, |reply| ProviderCommand::FileEdit { request, reply });
        wait_file_reply(queued, "remote file edit timed out")
    }

    pub(crate) fn queue_file_write(
        &self,
        binding: &Binding,
        request: FileWriteRequest,
    ) -> impl Future<Output = Result<FileWriteReply, String>> + use<> {
        let queued = self.queue_file_command(binding, |reply| ProviderCommand::FileWrite { request, reply });
        wait_file_reply(queued, "remote file write timed out")
    }

    fn queue_file_command<T>(
        &self,
        binding: &Binding,
        command: impl FnOnce(oneshot::Sender<Result<T, String>>) -> ProviderCommand,
    ) -> Result<oneshot::Receiver<Result<T, String>>, String> {
        let (_, tx) = self
            .lookup_sender(binding)
            .ok_or_else(|| "execution environment unavailable or generation mismatch".to_string())?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.try_send(command(reply_tx))
            .map_err(|_| "execution provider unavailable or busy".to_string())?;
        Ok(reply_rx)
    }

    /// Bounded chunk read of a regular workspace file on the bound provider.
    pub async fn read_artifact(
        &self,
        binding: &Binding,
        request: ReadArtifactRequest,
    ) -> Result<ReadArtifactReply, String> {
        let (_, tx) = self
            .lookup_sender(binding)
            .ok_or_else(|| "execution environment unavailable or generation mismatch".to_string())?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.try_send(ProviderCommand::ReadArtifact {
            request,
            reply: reply_tx,
        })
        .map_err(|_| "execution provider unavailable or busy".to_string())?;
        tokio::time::timeout(Duration::from_secs(15), reply_rx)
            .await
            .map_err(|_| "remote artifact read timed out".to_string())?
            .map_err(|_| "execution provider disconnected".to_string())?
    }

    /// Stage a workspace artifact from a bound `kaijutsu-kaishd` provider into
    /// the kernel's CAS as a private revision-scoped artifact (`docs/artifacts.md`)
    /// without giving the provider direct access to the kernel data directory.
    ///
    /// Checks caller standing against `db` BEFORE requesting any bytes from
    /// `kaishd`:
    /// - Performer must have `reads_cas` enabled.
    /// - Unless the caller presents a verified `OwnerUserKey`, `reader.context`
    ///   must exist, be performed by `reader.performer`, and be bound in
    ///   `context_execution` to this exact `binding`.
    /// - Fails closed on any DB error.
    ///
    /// On success, commits the staged digest as a private `@1` artifact
    /// (`ArtifactSourceKind::Kaishd`) owned by `reader.context` / `reader.performer`
    /// and returns `(artifact_id, content_hash, total_bytes, normalized_path)`.
    fn verify_stage_standing(
        binding: &Binding,
        reader: &crate::kernel_db::ArtifactReader,
        db: &parking_lot::Mutex<crate::kernel_db::KernelDb>,
    ) -> Result<(), String> {
        let guard = db.lock();
        let reads_cas = guard
            .character_reads_cas(reader.performer)
            .map_err(|e| format!("standing check failed: {e}"))?
            .unwrap_or(true);
        if !reads_cas {
            return Err(format!(
                "standing denied: performer '{}' does not read stored objects",
                guard.name_for(reader.performer)
            ));
        }
        let is_owner_audit = guard
            .is_verified_owner_audit(reader)
            .map_err(|e| format!("standing check failed: {e}"))?;
        if !is_owner_audit {
            let ctx_id = reader.context.ok_or_else(|| {
                "standing denied: staging a remote artifact requires a bound context or verified OwnerUserKey".to_string()
            })?;
            let ctx = guard
                .get_context(ctx_id)
                .map_err(|e| format!("standing check failed: {e}"))?
                .ok_or_else(|| format!("standing denied: context {ctx_id} not found"))?;
            if ctx.performer != Some(reader.performer) {
                return Err(format!(
                    "standing denied: caller does not perform context {ctx_id}"
                ));
            }
            let bound = guard
                .execution_binding(ctx_id)
                .map_err(|e| format!("standing check failed: {e}"))?
                .ok_or_else(|| {
                    format!("standing denied: context {ctx_id} has no remote execution binding")
                })?;
            if bound != *binding {
                return Err(format!(
                    "standing denied: context {ctx_id} is not bound to provider '{}'",
                    binding.provider
                ));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn stage_remote_artifact(
        &self,
        binding: &Binding,
        reader: &crate::kernel_db::ArtifactReader,
        db: &parking_lot::Mutex<crate::kernel_db::KernelDb>,
        cwd: &str,
        path: &str,
        mime_type: &str,
        store: &dyn kaijutsu_cas::ContentStore,
    ) -> Result<(String, kaijutsu_cas::ContentHash, u64, String), String> {
        // Pre-flight standing check (fail closed on DB errors).
        Self::verify_stage_standing(binding, reader, db)?;

        let mut offset: u64 = 0;
        let mut expected_total: Option<u64> = None;
        let mut normalized_path = String::new();
        let mut buf: Vec<u8> = Vec::new();
        loop {
            if offset > 0 {
                // Re-verify standing across chunks so mid-transfer revocation
                // stops staging immediately.
                Self::verify_stage_standing(binding, reader, db)?;
            }
            let reply = self
                .read_artifact(
                    binding,
                    ReadArtifactRequest {
                        workspace: binding.workspace.clone(),
                        generation: binding.generation.clone(),
                        cwd: cwd.to_string(),
                        path: path.to_string(),
                        offset,
                        max_bytes: MAX_ARTIFACT_CHUNK_BYTES,
                    },
                )
                .await?;
            let chunk = match reply {
                ReadArtifactReply::Ok(c) => c,
                ReadArtifactReply::Rejected(rej) => return Err(rej.message),
            };
            if let Some(prev) = expected_total {
                if chunk.path != normalized_path {
                    return Err(format!(
                        "remote artifact changed path mid-transfer ('{normalized_path}' -> '{}')",
                        chunk.path
                    ));
                }
                if chunk.total_bytes != prev {
                    return Err(format!(
                        "remote artifact '{normalized_path}' changed size mid-transfer ({prev} -> {})",
                        chunk.total_bytes
                    ));
                }
            } else {
                if chunk.total_bytes > MAX_ARTIFACT_STAGE_BYTES {
                    return Err(format!(
                        "remote artifact '{}' ({} bytes) exceeds staging limit ({MAX_ARTIFACT_STAGE_BYTES} bytes)",
                        chunk.path, chunk.total_bytes
                    ));
                }
                expected_total = Some(chunk.total_bytes);
                normalized_path = chunk.path.clone();
            }
            if offset.saturating_add(chunk.data.len() as u64) > MAX_ARTIFACT_STAGE_BYTES {
                return Err(format!(
                    "remote artifact '{normalized_path}' exceeded staging limit ({MAX_ARTIFACT_STAGE_BYTES} bytes)"
                ));
            }
            if chunk.data.is_empty() && !chunk.eof {
                return Err(format!(
                    "remote artifact '{normalized_path}' returned an empty non-EOF chunk at offset {offset}"
                ));
            }
            offset = offset.saturating_add(chunk.data.len() as u64);
            buf.extend_from_slice(&chunk.data);
            if chunk.eof {
                break;
            }
        }
        let total = buf.len() as u64;
        if let Some(expected) = expected_total
            && total != expected
        {
            return Err(format!(
                "remote artifact '{normalized_path}' size mismatch (expected {expected} bytes, got {total})"
            ));
        }

        // Re-verify standing immediately before writing CAS and DB rows.
        Self::verify_stage_standing(binding, reader, db)?;

        let expected_hash = kaijutsu_cas::ContentHash::from_data(&buf);
        let existed_before = store.exists(&expected_hash);
        let hash = store
            .store(&buf, mime_type)
            .map_err(|e| format!("store staged artifact '{normalized_path}' in CAS: {e}"))?;

        // Commit as a private revision-scoped artifact and record the audit row
        // atomically; if either fails and this call created the blob, unlink it
        // so failed staging never leaves legacy-readable bytes in CAS.
        let filename = std::path::Path::new(&normalized_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        let subject_raw = filename
            .as_deref()
            .unwrap_or("kaishd artifact")
            .chars()
            .take(crate::kernel_db::MAX_ARTIFACT_SUBJECT_COLS)
            .collect::<String>();
        let subject = if subject_raw.trim().is_empty() {
            "kaishd artifact".to_string()
        } else {
            subject_raw
        };
        let commit_res = {
            let guard = db.lock();
            guard
                .create_artifact(crate::kernel_db::PutArtifactParams {
                    artifact_id: None,
                    subject,
                    filename,
                    retention_class: crate::kernel_db::RetentionClass::SessionWork,
                    content_hash: hash.to_string(),
                    mime_type: mime_type.to_string(),
                    size_bytes: total as i64,
                    note: Some(format!("staged from kaishd provider '{}'", binding.provider)),
                    request_key: None,
                    origin: crate::kernel_db::NewArtifactOrigin {
                        actor_id: reader.performer,
                        requester_id: reader.requester,
                        context_id: reader.context,
                        block_key: None,
                        turn_id: None,
                        tool_call_key: None,
                        source_kind: crate::kernel_db::ArtifactSourceKind::Kaishd,
                        source_path: Some(normalized_path.clone()),
                    },
                })
                .and_then(|(art, _)| {
                    guard.record_cas_read(
                        &crate::kernel_db::CasRead {
                            requester: reader.requester,
                            performer: reader.performer,
                            context: reader.context,
                            hash: Some(hash.as_str()),
                            route: crate::kernel_db::CasReadRoute::KaishdStage,
                            owner_user_key: reader.owner_user_key,
                        },
                        true,
                    )?;
                    Ok(art)
                })
        };
        let art = match commit_res {
            Ok(art) => art,
            Err(e) => {
                if !existed_before {
                    let _ = store.remove(&hash);
                }
                return Err(format!("catalog staged artifact '{normalized_path}': {e}"));
            }
        };
        Ok((art.artifact_id, hash, total, normalized_path))
    }

    /// Non-blocking fire-and-forget cancel used by `CancelOnDrop`.
    fn try_cancel_fire_and_forget(&self, binding: &Binding, op_id: String, boot_id: Option<[u8; 16]>) {
        let _ = self.queue_command(binding, None, boot_id, |reply| ProviderCommand::Cancel { op_id, reply });
    }
}

fn redact_guarded_rejection(reject: &mut Reject) {
    reject.message = reject.reason.guarded_commit_message(false).into();
}

struct CancelOnDrop<'a> {
    registry: &'a Registry,
    binding: Binding,
    op_id: String,
    boot_id: Option<[u8; 16]>,
    armed: bool,
}

impl CancelOnDrop<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.registry
                .try_cancel_fire_and_forget(&self.binding, self.op_id.clone(), self.boot_id);
        }
    }
}

fn validate_hello(fingerprint: &str, hello: &Hello) -> Result<(), String> {
    kaijutsu_types::check_protocol_major(hello.protocol_major)?;
    if fingerprint.is_empty() || hello.provider != fingerprint {
        return Err("provider identity does not match authenticated SSH key".into());
    }
    if !valid_label(&hello.workspace) || !valid_label(&hello.generation) {
        return Err("invalid workspace or generation label".into());
    }
    if hello.workspace_root.is_empty() || !hello.workspace_root.starts_with('/') {
        return Err("workspace_root must be a non-empty absolute path".into());
    }
    if hello.boot_id == [0u8; 16] {
        return Err("boot_id must be non-zero".into());
    }
    if hello.conn_seq == 0 {
        return Err("conn_seq must be >= 1".into());
    }
    if hello.max_concurrent_ops == 0 {
        return Err("max_concurrent_ops must be >= 1".into());
    }
    if let Some(label) = &hello.label
        && !valid_provider_label(label)
    {
        return Err(format!("invalid provider label '{label}'"));
    }
    Ok(())
}

fn insert_session(
    inner: &mut RegistryInner,
    binding: Binding,
    hello: &Hello,
) -> Result<(ProviderInfo, mpsc::Receiver<ProviderCommand>), String> {
    if let Some(accepted) = inner.accepted_exports.get(&binding) {
        if accepted.root != hello.workspace_root {
            return Err("export root changed; configure a new generation before registering".into());
        }
        if accepted.profile != hello.profile {
            return Err("export profile changed; configure a new generation before registering".into());
        }
    } else {
        inner.accepted_exports.insert(binding.clone(), ExportBaseline {
            root: hello.workspace_root.clone(),
            profile: hello.profile,
        });
    }

    inner.next_attach_id += 1;
    let attach_id = inner.next_attach_id;
    let info = ProviderInfo {
        binding: binding.clone(),
        workspace_root: hello.workspace_root.clone(),
        boot_id: hello.boot_id,
        conn_seq: hello.conn_seq,
        profile: hello.profile,
        max_concurrent_ops: hello.max_concurrent_ops,
        confinement_backend: hello.confinement_backend.clone(),
        label: hello.label.clone(),
        attach_id,
    };
    let now = kaijutsu_types::now_millis();
    let (tx, rx) = mpsc::channel(64);
    inner
        .sessions
        .insert(binding.provider.clone(), SessionEntry {
            info: info.clone(),
            tx,
            connected_at_ms: now,
            last_heartbeat_ms: now,
            last_rtt_ms: None,
            healthy: true,
        });
    Ok((info, rx))
}

async fn wait_file_reply<T>(
    queued: Result<oneshot::Receiver<Result<T, String>>, String>,
    timeout_error: &'static str,
) -> Result<T, String> {
    tokio::time::timeout(Duration::from_secs(15), queued?)
        .await
        .map_err(|_| timeout_error.to_string())?
        .map_err(|_| "execution provider disconnected".to_string())?
}

async fn probe_alive(tx: &mpsc::Sender<ProviderCommand>, timeout: Duration) -> bool {
    let (reply_tx, reply_rx) = oneshot::channel();
    if tx.try_send(ProviderCommand::Ping { reply: reply_tx }).is_err() {
        return false;
    }
    matches!(tokio::time::timeout(timeout, reply_rx).await, Ok(Ok(Ok(()))))
}

async fn await_op_on(
    tx: &mpsc::Sender<ProviderCommand>,
    op_id: &str,
    guarded: bool,
) -> Result<OpStatusState, String> {
    let (reply_tx, reply_rx) = oneshot::channel();
    tx.try_send(ProviderCommand::AwaitOp {
        op_id: op_id.to_string(),
        reply: reply_tx,
    })
    .map_err(|_| "provider channel busy or closed".to_string())?;
    let status = reply_rx
        .await
        .map_err(|_| "provider channel closed during awaitOp".to_string())??;
    if guarded && status.op_id != op_id {
        return Err("provider returned status for a different operation".into());
    }
    Ok(status.state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use kaijutsu_types::kaishd::{RunOutcome, Termination};

    fn test_hello(provider: &str, generation: &str, boot_id: [u8; 16], conn_seq: u64) -> Hello {
        Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: provider.into(),
            workspace: "repo".into(),
            workspace_root: "/work/repo".into(),
            generation: generation.into(),
            boot_id,
            conn_seq,
            profile: Profile::ReadOnly,
            max_concurrent_ops: 4,
            confinement_backend: "none".into(),
            label: None,
        }
    }

    fn test_req(op_id: &str, generation: &str, program: &str) -> RunKaishRequest {
        RunKaishRequest {
            op_id: op_id.into(),
            workspace: "repo".into(),
            generation: generation.into(),
            cwd: String::new(),
            program: program.into(),
            stdin: None,
            env: Vec::new(),
            timeout_ms: 5_000,
            output_limit_bytes: 65_536,
            read_only: true,
            background: false,
        }
    }

    fn ok_outcome(stdout: &str) -> RunOutcome {
        RunOutcome {
            exit_code: 0,
            termination: Termination::Normal,
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            data_json: None,
            content_type: None,
            cwd: String::new(),
            truncated: false,
            duration_us: 42,
            source_head: None,
        }
    }

    #[tokio::test]
    async fn guarded_commit_pins_inspection_boot_and_recovers_without_relaunch() {
        let registry = Registry::new();
        let boot = [1; 16];
        let (info, mut original) = registry
            .register("key".into(), test_hello("key", "g1", boot, 1))
            .await.unwrap();
        let mut run = test_req("op-commit", "g1", "git commit -m 'fixture'");
        run.read_only = false;
        let req = CommitRequest { run, dirs: vec![], messages: vec!["fixture".into()] };
        let fingerprint = CommitFingerprint { version: 1, digest: [3; 32] };
        let (inspected_boot, inspection) = registry.queue_inspect_commit(&info.binding, req.clone(), None).unwrap();
        assert_eq!(inspected_boot, boot);
        let Ok(ProviderCommand::InspectCommit { request, reply }) = original.try_recv() else {
            panic!("inspection must enqueue only its typed command");
        };
        assert_eq!(request, req);
        let evidence = kaijutsu_types::kaishd::CommitEvidence {
            fingerprint, added: "a\n".into(), message: "fixture\n".into(), remotes: String::new(),
            author_email: "worker@example.org".into(), committer_email: "worker@example.org".into(),
        };
        let expected = InspectCommitReply::Inspected(evidence);
        reply.send(Ok(expected.clone())).unwrap();
        assert_eq!(inspection.await.unwrap(), expected);
        assert!(original.try_recv().is_err());

        let (_, mut replacement) = registry
            .register("key".into(), test_hello("key", "g1", boot, 2))
            .await.unwrap();
        let stale = registry.queue_guarded_commit(&info.binding, req.clone(), None, [2; 16], fingerprint);
        assert!(matches!(stale, Err(RunError::Unavailable(_))));
        assert!(replacement.try_recv().is_err());
        let launched = registry.queue_guarded_commit(&info.binding, req.clone(), None, inspected_boot, fingerprint).unwrap();
        let Ok(ProviderCommand::RunGuardedCommit { request, expected_fingerprint, reply }) = replacement.try_recv() else {
            panic!("launch must enqueue only its typed command");
        };
        assert_eq!(request, req);
        assert_eq!(expected_fingerprint, fingerprint);
        let (_, mut latest) = registry.register("key".into(), test_hello("key", "g1", boot, 3)).await.unwrap();
        drop(reply);
        tokio::pin!(launched);
        let cmd = tokio::select! {
            result = &mut launched => panic!("settled before provider status: {result:?}"),
            cmd = latest.recv() => cmd,
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("missing bounce recovery"),
        };
        let Some(ProviderCommand::AwaitOp { op_id, reply }) = cmd else {
            panic!("same-boot bounce must query the original op only");
        };
        assert_eq!(op_id, "op-commit");
        let outcome = ok_outcome("committed\n");
        reply.send(Ok(OpStatus { op_id, state: OpStatusState::Completed(outcome.clone()) })).unwrap();
        assert_eq!(launched.await.unwrap(), RunKaishReply::Completed(outcome));
        assert!(latest.try_recv().is_err());

        let mut next = req.clone();
        next.run.op_id = "op-interrupted".into();
        let interrupted = registry.queue_guarded_commit(&info.binding, next, None, inspected_boot, fingerprint).unwrap();
        let Ok(ProviderCommand::RunGuardedCommit { reply: pending, .. }) = latest.try_recv() else {
            panic!("expected an in-flight guarded run");
        };
        let current = registry.info_for_binding(&info.binding).unwrap();
        assert!(registry.detach("key", current.attach_id, false));
        let (_, mut restarted) = registry.register("key".into(), test_hello("key", "g1", [2; 16], 1)).await.unwrap();
        drop(interrupted);
        assert!(pending.is_closed());
        let stale = registry.queue_guarded_commit(&info.binding, req, None, inspected_boot, fingerprint);
        assert!(matches!(stale, Err(RunError::Unavailable(_))));
        assert!(matches!(restarted.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn bounce_displaces_old_socket_and_recovers_in_flight_op_via_await_op() {
        let r = Arc::new(Registry::with_timeouts(
            Duration::from_millis(100),
            Duration::from_millis(500),
        ));
        let boot1 = [1u8; 16];
        let (info1, mut cmds1) = r
            .register("key".into(), test_hello("key", "g1", boot1, 1))
            .await
            .unwrap();

        // Stale conn_seq refused.
        assert!(
            r.register("key".into(), test_hello("key", "g1", boot1, 1))
                .await
                .is_err()
        );

        let r2 = Arc::clone(&r);
        let binding = info1.binding.clone();
        let caller = tokio::spawn(async move {
            r2.run_kaish(&binding, test_req("op-1", "g1", "pwd")).await
        });

        // Receive RunKaish on conn 1, then drop conn 1 without replying (network bounce!).
        let Some(ProviderCommand::RunKaish { request, reply }) = cmds1.recv().await else {
            panic!("expected RunKaish");
        };
        assert_eq!(request.op_id, "op-1");

        // Reconnect with same boot_id and conn_seq=2 BEFORE conn 1 tears down.
        let (info2, mut cmds2) = r
            .register("key".into(), test_hello("key", "g1", boot1, 2))
            .await
            .unwrap();
        assert_ne!(info1.attach_id, info2.attach_id);

        // Old socket teardown must NOT evict attach_id 2!
        assert!(!r.detach("key", info1.attach_id, false));
        drop(reply);
        drop(cmds1);
        assert!(r.available(&info2.binding));

        // Caller automatically sends AwaitOp on conn 2 and recovers the completed outcome!
        let Some(ProviderCommand::AwaitOp { op_id, reply }) = cmds2.recv().await else {
            panic!("expected AwaitOp after bounce");
        };
        assert_eq!(op_id, "op-1");
        reply
            .send(Ok(OpStatus {
                op_id: "op-1".into(),
                state: OpStatusState::Completed(ok_outcome("/work/repo\n")),
            }))
            .unwrap();

        let res = caller.await.unwrap().unwrap();
        assert_eq!(res, RunKaishReply::Completed(ok_outcome("/work/repo\n")));
    }

    #[tokio::test]
    async fn split_brain_refused_while_old_boot_answers_ping_and_displaced_when_dead() {
        let r = Arc::new(Registry::with_timeouts(
            Duration::from_millis(80),
            Duration::from_millis(300),
        ));
        let boot1 = [1u8; 16];
        let boot2 = [2u8; 16];
        let (info1, mut cmds1) = r
            .register("key".into(), test_hello("key", "g1", boot1, 1))
            .await
            .unwrap();

        // While boot1 answers Ping, boot2 MUST be refused loudly (split-brain guard).
        let responder = tokio::spawn(async move {
            if let Some(ProviderCommand::Ping { reply }) = cmds1.recv().await {
                let _ = reply.send(Ok(()));
            }
            cmds1
        });
        let err = r
            .register("key".into(), test_hello("key", "g1", boot2, 1))
            .await
            .expect_err("split-brain must be refused");
        assert!(err.contains("split-brain"), "{err}");
        let mut cmds1 = responder.await.unwrap();

        // Now start an in-flight op on boot1, stop answering pings, and reconnect with boot2.
        let r2 = Arc::clone(&r);
        let binding = info1.binding.clone();
        let caller = tokio::spawn(async move {
            r2.run_kaish(&binding, test_req("op-crash", "g1", "find .")).await
        });
        let Some(ProviderCommand::RunKaish { reply: _hung_reply, .. }) = cmds1.recv().await else {
            panic!("expected RunKaish");
        };

        // Keep cmds1 open without answering Ping -> probe times out -> boot2 displaces boot1!
        let (info2, _cmds2) = r
            .register("key".into(), test_hello("key", "g1", boot2, 1))
            .await
            .expect("dead boot1 must be displaced by boot2");
        assert_eq!(info2.boot_id, boot2);
        drop(_hung_reply);
        drop(cmds1);

        // Prior in-flight op gets StreamClosed (Unknown), never re-run!
        let err = caller.await.unwrap().expect_err("crashed op must return StreamClosed");
        assert!(matches!(err, RunError::StreamClosed(_)), "{err:?}");
    }

    #[tokio::test]
    async fn restart_preserves_binding_but_new_generation_refuses_old_dispatch() {
        let r = Registry::new();
        let hello = |generation, boot| {
            let mut hello = test_hello("key", generation, [boot; 16], 1);
            hello.label = Some("build/linux".into());
            hello
        };
        let (original, _cmds) = r.register("key".into(), hello("g1", 1)).await.unwrap();
        assert!(r.detach("key", original.attach_id, false));

        let (restarted, _cmds) = r.register("key".into(), hello("g1", 2)).await.unwrap();
        assert_ne!(restarted.boot_id, original.boot_id);
        assert_eq!(r.info_for_binding(&original.binding), Some(restarted.clone()));
        assert!(r.detach("key", restarted.attach_id, false));

        let (updated, mut cmds) = r.register("key".into(), hello("g2", 3)).await.unwrap();
        assert_eq!(r.resolve("build/linux", "repo").unwrap(), updated.binding);
        assert!(r.available(&updated.binding));
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            r.run_kaish(&original.binding, test_req("old-op", "g1", "pwd")),
        )
        .await
        .expect("stale binding must be refused without waiting for a provider reply");
        assert!(matches!(&result, Err(RunError::Unavailable(_))), "{result:?}");
        assert!(matches!(cmds.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn restart_requires_new_generation_for_changed_export_root() {
        let r = Registry::new();
        let (original, _cmds) = r
            .register("key".into(), test_hello("key", "g1", [1; 16], 1))
            .await
            .unwrap();
        assert!(r.detach("key", original.attach_id, false));

        let mut moved = test_hello("key", "g1", [2; 16], 1);
        moved.workspace_root = "/work/replacement".into();
        let result = r.register("key".into(), moved.clone()).await;
        assert!(result.is_err(), "a new root must not register under the old generation");
        assert!(!r.available(&original.binding));

        moved.generation = "g2".into();
        let (updated, _cmds) = r.register("key".into(), moved).await.unwrap();
        assert!(r.available(&updated.binding));
        assert!(!r.available(&original.binding));
    }

    #[tokio::test]
    async fn bounce_refuses_changed_profile_without_replacing_the_attachment() {
        let r = Registry::new();
        let boot = [1; 16];
        let (original, _cmds) = r
            .register("key".into(), test_hello("key", "g1", boot, 1))
            .await
            .unwrap();
        let mut changed = test_hello("key", "g1", boot, 2);
        changed.profile = Profile::Exec;
        let result = r.register("key".into(), changed).await;
        assert!(result.is_err(), "a new profile must not register under the old generation");
        assert_eq!(r.info_for_binding(&original.binding), Some(original));
    }

    #[tokio::test]
    async fn project_cwd_probe_uses_a_bounded_read_only_pwd_and_checks_the_outcome() {
        let r = Registry::new();
        let mut hello = test_hello("key", "g1", [1; 16], 1);
        hello.profile = Profile::Exec;
        let (original, _cmds) = r.register("key".into(), hello.clone()).await.unwrap();
        assert!(r.detach("key", original.attach_id, false));
        hello.boot_id = [2; 16];
        hello.label = Some("build/linux".into());
        let (_, mut cmds) = r.register("key".into(), hello).await.unwrap();

        let cwd = "team; docs/sub";
        for (exit_code, returned_cwd, stdout, ok) in [
            (0, cwd, "not a path\n", true),
            (1, cwd, "/work/repo/team; docs/sub\n", false),
            (0, "other", "/work/repo/team; docs/sub\n", false),
            (0, "./team; docs/sub", "/work/repo/team; docs/sub\n", false),
        ] {
            let call = r.validate_project_cwd(
                &original.binding,
                &original.workspace_root,
                original.profile,
                "./team; docs//sub/",
            );
            tokio::pin!(call);
            let cmd = tokio::select! {
                result = &mut call => panic!("validation finished without a provider probe: {result:?}"),
                cmd = cmds.recv() => cmd,
                _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("provider probe was not sent"),
            };
            let Some(ProviderCommand::RunKaish { request, reply }) = cmd else {
                panic!("expected a RunKaish probe");
            };
            assert_eq!(request.workspace, original.binding.workspace);
            assert_eq!(request.generation, original.binding.generation);
            assert_eq!(request.program, "pwd");
            assert_eq!(request.cwd, cwd);
            assert!(request.read_only && !request.background);
            assert!(request.stdin.is_none() && request.env.is_empty());
            assert!((1..=5_000).contains(&request.timeout_ms));
            assert!((1..=4_096).contains(&request.output_limit_bytes));

            let mut outcome = ok_outcome(stdout);
            outcome.exit_code = exit_code;
            outcome.cwd = returned_cwd.into();
            reply.send(Ok(RunKaishReply::Completed(outcome))).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(2), &mut call)
                .await
                .expect("validation did not settle after the provider reply");
            assert_eq!(result.is_ok(), ok, "exit={exit_code}, cwd={returned_cwd:?}: {result:?}");
            assert!(matches!(cmds.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
    }

    #[tokio::test]
    async fn project_cwd_probe_refuses_stale_bindings_and_invalid_paths_without_rpc() {
        let r = Registry::new();
        let (info, mut cmds) = r
            .register("key".into(), test_hello("key", "g2", [1; 16], 1))
            .await
            .unwrap();
        let mut stale = info.binding.clone();
        stale.generation = "g1".into();
        let binding = &info.binding;
        let root = info.workspace_root.as_str();
        let profile = info.profile;
        for (binding, root, profile, cwd) in [
            (&stale, root, profile, "src"),
            (binding, "/work/replacement", profile, "src"),
            (binding, root, Profile::Exec, "src"),
            (binding, root, profile, "/work/repo/src"),
            (binding, root, profile, "src/../docs"),
            (binding, root, profile, "src\0docs"),
        ] {
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                r.validate_project_cwd(binding, root, profile, cwd),
            )
            .await
            .expect("invalid validation request did not return promptly");
            assert!(result.is_err(), "accepted {binding:?}, {root}, {profile:?}, {cwd:?}");
            assert!(matches!(cmds.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
    }

    #[tokio::test]
    async fn dropping_in_flight_run_kaish_sends_cancel_on_drop() {
        let r = Arc::new(Registry::new());
        let boot1 = [3u8; 16];
        let (info1, mut cmds1) = r
            .register("key".into(), test_hello("key", "g1", boot1, 1))
            .await
            .unwrap();

        let r2 = Arc::clone(&r);
        let binding = info1.binding.clone();
        let handle = tokio::spawn(async move {
            r2.run_kaish(&binding, test_req("op-cancel", "g1", "grep foo .")).await
        });

        let Some(ProviderCommand::RunKaish { request, reply: _hold }) = cmds1.recv().await else {
            panic!("expected RunKaish");
        };
        assert_eq!(request.op_id, "op-cancel");

        handle.abort();
        let _ = handle.await;

        let Some(ProviderCommand::Cancel { op_id, .. }) = cmds1.recv().await else {
            panic!("expected CancelOnDrop");
        };
        assert_eq!(op_id, "op-cancel");
    }

    #[tokio::test]
    async fn stage_remote_artifact_rejects_inconsistent_or_oversized_transfers() {
        use kaijutsu_types::kaishd::ReadArtifactOutcome;

        async fn run_case(
            replies: Vec<ReadArtifactReply>,
        ) -> Result<(String, kaijutsu_cas::ContentHash, u64, String), String> {
            let r = Arc::new(Registry::new());
            let (info, mut cmds) = r
                .register("key".into(), test_hello("key", "g1", [4u8; 16], 1))
                .await
                .unwrap();
            let responder = tokio::spawn(async move {
                for rep in replies {
                    if let Some(ProviderCommand::ReadArtifact { reply, .. }) = cmds.recv().await {
                        let _ = reply.send(Ok(rep));
                    }
                }
            });
            let db = parking_lot::Mutex::new(crate::kernel_db::KernelDb::temporary().unwrap());
            let owner = crate::kernel_db::ArtifactReader {
                requester: kaijutsu_types::PrincipalId::system(),
                performer: kaijutsu_types::PrincipalId::system(),
                context: None,
                owner_user_key: true,
            };
            let store = kaijutsu_cas::FileStore::at_path(tempfile::tempdir().unwrap().keep());
            let out = r
                .stage_remote_artifact(
                    &info.binding,
                    &owner,
                    &db,
                    "",
                    "out.bin",
                    "application/octet-stream",
                    &store,
                )
                .await;
            let _ = responder.await;
            out
        }

        // Mid-transfer size change.
        let err = run_case(vec![
            ReadArtifactReply::Ok(ReadArtifactOutcome { data: vec![1; 4], total_bytes: 8, eof: false, path: "out.bin".into() }),
            ReadArtifactReply::Ok(ReadArtifactOutcome { data: vec![2; 4], total_bytes: 12, eof: true, path: "out.bin".into() }),
        ]).await.unwrap_err();
        assert!(err.contains("changed size"), "{err}");

        // Mid-transfer path change.
        let err = run_case(vec![
            ReadArtifactReply::Ok(ReadArtifactOutcome { data: vec![1; 4], total_bytes: 8, eof: false, path: "out.bin".into() }),
            ReadArtifactReply::Ok(ReadArtifactOutcome { data: vec![2; 4], total_bytes: 8, eof: true, path: "other.bin".into() }),
        ]).await.unwrap_err();
        assert!(err.contains("changed path"), "{err}");

        // Over 16 MiB total size cap.
        let err = run_case(vec![
            ReadArtifactReply::Ok(ReadArtifactOutcome { data: vec![], total_bytes: MAX_ARTIFACT_STAGE_BYTES + 1, eof: false, path: "out.bin".into() }),
        ]).await.unwrap_err();
        assert!(err.contains("staging limit"), "{err}");

        // Early EOF size mismatch.
        let err = run_case(vec![
            ReadArtifactReply::Ok(ReadArtifactOutcome { data: vec![1; 4], total_bytes: 8, eof: true, path: "out.bin".into() }),
        ]).await.unwrap_err();
        assert!(err.contains("size mismatch"), "{err}");

        // Empty non-EOF chunk.
        let err = run_case(vec![
            ReadArtifactReply::Ok(ReadArtifactOutcome { data: vec![], total_bytes: 8, eof: false, path: "out.bin".into() }),
        ]).await.unwrap_err();
        assert!(err.contains("empty non-EOF"), "{err}");
    }

    #[tokio::test]
    async fn stage_remote_artifact_checks_standing_and_creates_private_artifact() {
        use kaijutsu_types::kaishd::ReadArtifactOutcome;

        let r = Arc::new(Registry::new());
        let (info, mut cmds) = r
            .register("key".into(), test_hello("key", "g1", [5u8; 16], 1))
            .await
            .unwrap();
        let db = parking_lot::Mutex::new(crate::kernel_db::KernelDb::temporary().unwrap());
        let worker = kaijutsu_types::PrincipalId::new();
        let outsider = kaijutsu_types::PrincipalId::new();
        let bound_ctx = kaijutsu_types::ContextId::new();
        let other_ctx = kaijutsu_types::ContextId::new();
        {
            let guard = db.lock();
            for (ctx, perf, label) in [(bound_ctx, worker, "bound"), (other_ctx, outsider, "other")] {
                let ws_id = guard.get_or_create_default_workspace(perf).unwrap();
                guard
                    .insert_document(&crate::kernel_db::DocumentRow {
                        document_id: ctx,
                        workspace_id: ws_id,
                        doc_kind: kaijutsu_types::DocKind::Conversation,
                        language: None,
                        path: None,
                        created_at: 1,
                        created_by: perf,
                    })
                    .unwrap();
                guard
                    .insert_context(&crate::kernel_db::ContextRow {
                        context_id: ctx,
                        label: Some(label.into()),
                        system_prompt: None,
                        context_state: kaijutsu_types::ContextState::Live,
                        created_at: 1,
                        created_by: perf,
                        forked_from: None,
                        fork_kind: None,
                        archived_at: None,
                        workspace_id: None,
                        preset_id: None,
                        concluded_at: None,
                        last_activity_at: Some(1),
                        promoted_at: None,
                        pinned_slot: None,
                        demoted_at: None,
                        paused_at: None,
                        origin_host: None,
                        performer: Some(perf),
                        supervisor_ctx: None,
                        persona: None,
                        board_id: None,
                    })
                    .unwrap();
            }
            guard.insert_execution_binding(bound_ctx, &info.binding).unwrap();
        }

        let store = kaijutsu_cas::FileStore::at_path(tempfile::tempdir().unwrap().keep());
        // Outsider context (not bound to this provider) MUST be denied before any RPC hits kaishd!
        let r_out = crate::kernel_db::ArtifactReader {
            requester: outsider,
            performer: outsider,
            context: Some(other_ctx),
            owner_user_key: false,
        };
        let denied = r
            .stage_remote_artifact(&info.binding, &r_out, &db, "", "out.bin", "text/plain", &store)
            .await
            .unwrap_err();
        assert!(denied.contains("standing denied"), "{denied}");
        assert!(cmds.try_recv().is_err(), "denied caller must not send ReadArtifact to kaishd");

        // Bound context succeeds and creates a private artifact unreadable by outsider via raw hash!
        let responder = tokio::spawn(async move {
            if let Some(ProviderCommand::ReadArtifact { reply, .. }) = cmds.recv().await {
                let _ = reply.send(Ok(ReadArtifactReply::Ok(ReadArtifactOutcome {
                    data: b"build-secret".to_vec(),
                    total_bytes: 12,
                    eof: true,
                    path: "out.bin".into(),
                })));
            }
        });
        let r_bound = crate::kernel_db::ArtifactReader {
            requester: worker,
            performer: worker,
            context: Some(bound_ctx),
            owner_user_key: false,
        };
        let (art_id, hash, size, _) = r
            .stage_remote_artifact(&info.binding, &r_bound, &db, "", "out.bin", "text/plain", &store)
            .await
            .unwrap();
        let _ = responder.await;
        assert_eq!(size, 12);
        assert!(!art_id.is_empty());

        assert!(db.lock().can_read_cas_hash(hash.as_str(), &r_bound).unwrap());
        assert!(!db.lock().can_read_cas_hash(hash.as_str(), &r_out).unwrap(), "staged artifact must be private to bound context");
    }
}
