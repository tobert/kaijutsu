//! Bounded in-memory operation table for `kaijutsu-kaishd`.
//!
//! - Shell runs, guarded commits, and inspections share `max_concurrent_ops`.
//! - Dedicated 16 MiB worker threads keep repository and shell work off the RPC loop.
//! - Runs survive a dropped RPC and retain bounded FIFO outcomes for same-boot
//!   `queryStatus` / `awaitOp` recovery. Inspections only reply to their current caller.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_confinement::ConfinementHandle;
use kaijutsu_types::kaishd::{
    CommitFingerprint, CommitRequest, FileEditReply, FileEditRequest, FileReadReply, FileReadRequest,
    FileWriteReply, FileWriteRequest, InspectCommitReply, OpStatus, OpStatusState, Profile,
    ReadArtifactReply, ReadArtifactRequest, Reject, RejectReason, RunKaishReply, RunKaishRequest,
};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::audit::Audit;
use crate::backend::execute_kaish;
use crate::guarded_commit;
use crate::mounts::Workspace;

const MAX_FINISHED_CACHE: usize = 64;

#[derive(PartialEq, Eq)]
enum OpBinding {
    Normal,
    Guarded {
        expected: CommitFingerprint,
        request_digest: [u8; 32],
    },
}

struct ActiveOp {
    binding: OpBinding,
    cancel: CancellationToken,
    done_rx: watch::Receiver<Option<RunKaishReply>>,
}

struct FinishedOp {
    binding: OpBinding,
    reply: RunKaishReply,
}

struct TableInner {
    active: HashMap<String, ActiveOp>,
    inspections: usize,
    finished: HashMap<String, FinishedOp>,
    finished_order: VecDeque<String>,
}

pub(crate) struct OpTable {
    workspace: Arc<Workspace>,
    git_account: guarded_commit::GitAccount,
    confinement: ConfinementHandle,
    workspace_label: String,
    generation: String,
    profile: Profile,
    max_concurrent_ops: usize,
    audit: Option<Arc<Audit>>,
    inner: Mutex<TableInner>,
    #[cfg(test)]
    ordinary_starts: Option<Mutex<(usize, usize)>>,
}

// Hold capacity until the worker exits, even if the RPC is canceled while
// synchronous repository reads are still running.
struct InspectionSlot(Arc<OpTable>);

impl Drop for InspectionSlot {
    fn drop(&mut self) {
        self.0.inner.lock().inspections -= 1;
    }
}

/// Handle returned when an op is admitted or immediately resolved.
pub(crate) enum StartOutcome {
    Immediate(RunKaishReply),
    Running(watch::Receiver<Option<RunKaishReply>>),
}

impl OpTable {
    pub(crate) fn new(
        workspace: Arc<Workspace>,
        confinement: ConfinementHandle,
        workspace_label: String,
        generation: String,
        profile: Profile,
        max_concurrent_ops: u32,
        audit: Option<Arc<Audit>>,
    ) -> Self {
        Self::with_git_account(
            workspace, confinement, workspace_label, generation, profile, max_concurrent_ops, audit,
            guarded_commit::GitAccount::provider(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_git_account(
        workspace: Arc<Workspace>,
        confinement: ConfinementHandle,
        workspace_label: String,
        generation: String,
        profile: Profile,
        max_concurrent_ops: u32,
        audit: Option<Arc<Audit>>,
        git_account: guarded_commit::GitAccount,
    ) -> Self {
        Self {
            workspace,
            git_account,
            confinement,
            workspace_label,
            generation,
            profile,
            max_concurrent_ops: (max_concurrent_ops.max(1)) as usize,
            audit,
            inner: Mutex::new(TableInner {
                active: HashMap::new(),
                inspections: 0,
                finished: HashMap::new(),
                finished_order: VecDeque::new(),
            }),
            #[cfg(test)]
            ordinary_starts: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_guarded_e2e(
        workspace: Arc<Workspace>,
        workspace_label: String,
        generation: String,
        git_account: guarded_commit::GitAccount,
    ) -> Self {
        let mut table = Self::with_git_account(
            workspace, ConfinementHandle::noop_for_tests(), workspace_label, generation,
            Profile::Exec, 1, None, git_account,
        );
        table.ordinary_starts = Some(Mutex::new((0, 0)));
        table
    }

    #[cfg(test)]
    pub(crate) fn ordinary_start_count(&self) -> usize {
        self.ordinary_starts.as_ref().expect("requires a guarded test table").lock().0
    }

    #[cfg(test)]
    pub(crate) fn disallowed_ordinary_start_count(&self) -> usize {
        self.ordinary_starts.as_ref().expect("requires a guarded test table").lock().1
    }

    #[cfg(test)]
    pub(crate) fn count_ordinary_start(&self, req: Option<&RunKaishRequest>) -> bool {
        let Some(counts) = &self.ordinary_starts else { return true };
        // Project setup probes cwd with precisely this read-only builtin. The
        // backend validates cwd before evaluating it and cannot launch a child.
        let allowed = req.is_some_and(|req| {
            req.program == "pwd" && req.read_only && !req.background && req.stdin.is_none()
                && req.env.is_empty() && self.check_workspace(req).is_ok()
        });
        let mut counts = counts.lock();
        counts.0 += 1;
        counts.1 += usize::from(!allowed);
        allowed
    }

    pub(crate) fn start(self: &Arc<Self>, req: RunKaishRequest) -> StartOutcome {
        #[cfg(test)]
        if !self.count_ordinary_start(Some(&req)) {
            return StartOutcome::Immediate(RunKaishReply::Rejected(policy_denied(
                "ordinary shell run refused by guarded commit test",
            )));
        }
        let start = Instant::now();
        if let Err(reject) = self.check_workspace(&req) {
            self.audit_request(start, &req.op_id, false, false);
            return StartOutcome::Immediate(RunKaishReply::Rejected(reject));
        }
        let workspace = Arc::clone(&self.workspace);
        let confinement = self.confinement.clone();
        let profile = self.profile;
        self.start_run(start, req.op_id.clone(), OpBinding::Normal, move |rt, cancel| {
            rt.block_on(execute_kaish(workspace, confinement, profile, req, cancel))
        })
    }

    fn start_run(
        self: &Arc<Self>,
        start: Instant,
        op_id: String,
        binding: OpBinding,
        work: impl FnOnce(Runtime, CancellationToken) -> RunKaishReply + Send + 'static,
    ) -> StartOutcome {
        let (done_tx, done_rx) = watch::channel(None);
        let cancel = CancellationToken::new();

        {
            let mut inner = self.inner.lock();
            let refused = if let Some(existing) = inner.finished.get(&op_id) {
                if existing.binding == binding {
                    return StartOutcome::Immediate(existing.reply.clone());
                }
                Some(op_id_conflict())
            } else if let Some(existing) = inner.active.get(&op_id) {
                if existing.binding == binding {
                    return StartOutcome::Running(existing.done_rx.clone());
                }
                Some(op_id_conflict())
            } else if inner.active.len() + inner.inspections >= self.max_concurrent_ops {
                Some(self.busy())
            } else {
                None
            };
            if let Some(reject) = refused {
                self.audit_request(start, &op_id, false, false);
                return StartOutcome::Immediate(RunKaishReply::Rejected(reject));
            }
            inner.active.insert(
                op_id.clone(),
                ActiveOp {
                    binding,
                    cancel: cancel.clone(),
                    done_rx: done_rx.clone(),
                },
            );
        }

        let table = Arc::clone(self);
        let worker_id = op_id.clone();
        let worker_done = done_tx.clone();
        if spawn_worker(move |rt| {
            let reply = match rt {
                Ok(rt) => work(rt, cancel),
                Err(_) => RunKaishReply::Rejected(policy_denied("failed to build worker runtime")),
            };
            let ok = matches!(&reply, RunKaishReply::Completed(o) if o.exit_code == 0);
            table.audit_request(start, &worker_id, true, ok);
            table.finish(&worker_id, reply, &worker_done);
        }).is_err() {
            let reply = RunKaishReply::Rejected(worker_unavailable());
            self.audit_request(start, &op_id, false, false);
            self.finish(&op_id, reply.clone(), &done_tx);
            return StartOutcome::Immediate(reply);
        }

        StartOutcome::Running(done_rx)
    }

    pub(crate) async fn inspect_commit(self: &Arc<Self>, req: &CommitRequest) -> InspectCommitReply {
        let start = Instant::now();
        let op_id = &req.run.op_id;
        let reject = |reject| {
            self.audit_request(start, op_id, false, false);
            InspectCommitReply::Rejected(reject)
        };
        if let Err(reason) = self.check_commit(req) {
            return reject(reason);
        }
        let slot = {
            let mut inner = self.inner.lock();
            if inner.active.len() + inner.inspections >= self.max_concurrent_ops {
                return reject(self.busy());
            }
            inner.inspections += 1;
            InspectionSlot(Arc::clone(self))
        };
        let timeout_ms = if req.run.timeout_ms == 0 { 60_000 } else { req.run.timeout_ms.min(3_600_000) };
        let deadline = start + Duration::from_millis(timeout_ms);
        let owned_req = req.clone();
        let (mut tx, rx) = oneshot::channel();
        if spawn_worker(move |rt| {
            let reply = match rt {
                Ok(rt) => rt.block_on(async {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => None,
                        result = guarded_commit::inspect(&slot.0.workspace, &owned_req, &slot.0.git_account) => Some(match result {
                            Ok(evidence) => InspectCommitReply::Inspected(evidence),
                            Err(reason) => InspectCommitReply::Rejected(policy_denied(reason)),
                        }),
                    }
                }),
                Err(_) => Some(InspectCommitReply::Rejected(policy_denied("failed to build worker runtime"))),
            };
            let ok = matches!(&reply, Some(InspectCommitReply::Inspected(_)))
                && !tx.is_closed() && Instant::now() < deadline;
            slot.0.audit_request(start, &owned_req.run.op_id, true, ok);
            drop(slot);
            if let Some(reply) = reply {
                let _ = tx.send(reply);
            }
        }).is_err() {
            return reject(worker_unavailable());
        }
        match tokio::time::timeout_at(deadline.into(), rx).await {
            Ok(Ok(reply)) if Instant::now() < deadline => reply,
            Ok(Err(_)) => InspectCommitReply::Rejected(policy_denied("inspection worker stopped before replying")),
            _ => InspectCommitReply::Rejected(policy_denied("guarded commit inspection timed out")),
        }
    }

    pub(crate) fn start_guarded_commit(
        self: &Arc<Self>,
        req: CommitRequest,
        expected: CommitFingerprint,
    ) -> StartOutcome {
        let start = Instant::now();
        let reject = |reason| {
            self.audit_request(start, &req.run.op_id, false, false);
            StartOutcome::Immediate(RunKaishReply::Rejected(reason))
        };
        if let Err(reason) = self.check_commit(&req) {
            return reject(reason);
        }
        if let Err(reason) = expected.validate() {
            return reject(policy_denied(reason));
        }
        // The proof describes the candidate. The request digest also pins exact
        // execution inputs such as the caller's timeout without retaining them.
        let Ok(encoded) = serde_json::to_vec(&req) else {
            return reject(policy_denied("could not bind guarded commit request"));
        };
        let binding = OpBinding::Guarded {
            expected,
            request_digest: Sha256::digest(encoded).into(),
        };
        let workspace = Arc::clone(&self.workspace);
        let account = self.git_account.clone();
        self.start_run(start, req.run.op_id.clone(), binding, move |rt, cancel| {
            rt.block_on(guarded_commit::run(workspace, req, &account, expected, cancel))
        })
    }

    fn check_workspace(&self, req: &RunKaishRequest) -> Result<(), Reject> {
        if req.workspace != self.workspace_label || req.generation != self.generation {
            return Err(Reject {
                reason: RejectReason::WorkspaceMismatch,
                message: "workspace or generation mismatch".into(),
            });
        }
        Ok(())
    }

    fn check_commit(&self, req: &CommitRequest) -> Result<(), Reject> {
        self.check_workspace(&req.run)?;
        if self.profile != Profile::Exec || self.workspace.deny_git {
            return Err(policy_denied("guarded commit requires a writable provider with Git enabled"));
        }
        req.validate().map_err(policy_denied)
    }

    fn busy(&self) -> Reject {
        Reject {
            reason: RejectReason::Busy,
            message: format!("provider busy: max_concurrent_ops ({}) reached", self.max_concurrent_ops),
        }
    }

    fn audit_request(&self, start: Instant, op_id: &str, admitted: bool, ok: bool) {
        if let Some(log) = &self.audit {
            log.request(start, op_id, admitted, ok);
        }
    }

    pub(crate) async fn file_read(&self, req: &FileReadRequest) -> FileReadReply {
        if req.workspace != self.workspace_label || req.generation != self.generation {
            return FileReadReply::Rejected(Reject {
                reason: RejectReason::WorkspaceMismatch,
                message: "workspace or generation mismatch".into(),
            });
        }
        self.workspace.file_read_hashline(req).await
    }

    pub(crate) async fn file_edit(&self, req: &FileEditRequest) -> FileEditReply {
        if req.workspace != self.workspace_label || req.generation != self.generation {
            return FileEditReply::Rejected(Reject {
                reason: RejectReason::WorkspaceMismatch,
                message: "workspace or generation mismatch".into(),
            });
        }
        if self.profile == Profile::ReadOnly {
            return FileEditReply::Rejected(Reject {
                reason: RejectReason::PolicyDenied,
                message: "file_edit is refused on a read-only workspace provider".into(),
            });
        }
        self.workspace.file_edit_confined(req).await
    }

    pub(crate) async fn file_write(&self, req: &FileWriteRequest) -> FileWriteReply {
        if req.workspace != self.workspace_label || req.generation != self.generation {
            return FileWriteReply::Rejected(Reject {
                reason: RejectReason::WorkspaceMismatch,
                message: "workspace or generation mismatch".into(),
            });
        }
        if self.profile == Profile::ReadOnly {
            return FileWriteReply::Rejected(Reject {
                reason: RejectReason::PolicyDenied,
                message: "file_write is refused on a read-only workspace provider".into(),
            });
        }
        self.workspace.file_write_confined(req).await
    }

    pub(crate) async fn read_artifact(&self, req: &ReadArtifactRequest) -> ReadArtifactReply {
        if req.workspace != self.workspace_label || req.generation != self.generation {
            return ReadArtifactReply::Rejected(Reject {
                reason: RejectReason::WorkspaceMismatch,
                message: "workspace or generation mismatch".into(),
            });
        }
        self.workspace.read_artifact_chunk(req).await
    }

    fn finish(
        &self,
        op_id: &str,
        reply: RunKaishReply,
        done_tx: &watch::Sender<Option<RunKaishReply>>,
    ) {
        {
            let mut inner = self.inner.lock();
            let active = inner.active.remove(op_id).expect("only admitted workers can finish");
            inner.finished.insert(op_id.to_string(), FinishedOp {
                binding: active.binding,
                reply: reply.clone(),
            });
            inner.finished_order.push_back(op_id.to_string());
            while inner.finished_order.len() > MAX_FINISHED_CACHE {
                if let Some(evicted) = inner.finished_order.pop_front() {
                    inner.finished.remove(&evicted);
                }
            }
        }
        let _ = done_tx.send(Some(reply));
    }

    /// Snapshot status for a list of op IDs (non-blocking).
    pub(crate) fn query_status(&self, op_ids: &[String]) -> Vec<OpStatus> {
        let inner = self.inner.lock();
        op_ids
            .iter()
            .map(|id| {
                let state = if let Some(reply) = inner.finished.get(id) {
                    reply_to_state(reply.reply.clone())
                } else if inner.active.contains_key(id) {
                    OpStatusState::Running
                } else {
                    OpStatusState::Unknown
                };
                OpStatus {
                    op_id: id.clone(),
                    state,
                }
            })
            .collect()
    }

    /// Request best-effort cancellation of an active op.
    pub(crate) fn cancel(&self, op_id: &str) -> bool {
        let inner = self.inner.lock();
        if let Some(active) = inner.active.get(op_id) {
            active.cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Await an active or recently-finished op (returns `Unknown` if not found).
    pub(crate) async fn await_op(&self, op_id: &str) -> OpStatus {
        let rx = {
            let inner = self.inner.lock();
            if let Some(reply) = inner.finished.get(op_id) {
                return OpStatus {
                    op_id: op_id.to_string(),
                    state: reply_to_state(reply.reply.clone()),
                };
            }
            inner.active.get(op_id).map(|a| a.done_rx.clone())
        };
        let Some(mut rx) = rx else {
            return OpStatus {
                op_id: op_id.to_string(),
                state: OpStatusState::Unknown,
            };
        };
        let reply = wait_watch(&mut rx).await;
        OpStatus {
            op_id: op_id.to_string(),
            state: match reply {
                Some(r) => reply_to_state(r),
                None => OpStatusState::Unknown,
            },
        }
    }
}

fn spawn_worker(work: impl FnOnce(std::io::Result<Runtime>) + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("kaishd-op".into())
        .stack_size(kaish_kernel::RECOMMENDED_STACK_SIZE)
        .spawn(move || work(tokio::runtime::Builder::new_current_thread().enable_all().build()))
        .map(|_| ())
}

fn policy_denied(message: impl Into<String>) -> Reject {
    Reject { reason: RejectReason::PolicyDenied, message: message.into() }
}

fn op_id_conflict() -> Reject {
    policy_denied("operation ID is already bound to a different request")
}

fn worker_unavailable() -> Reject {
    Reject { reason: RejectReason::Busy, message: "failed to spawn op worker thread".into() }
}

pub(crate) async fn wait_watch(
    rx: &mut watch::Receiver<Option<RunKaishReply>>,
) -> Option<RunKaishReply> {
    loop {
        if let Some(reply) = rx.borrow().clone() {
            return Some(reply);
        }
        if rx.changed().await.is_err() {
            return rx.borrow().clone();
        }
    }
}

fn reply_to_state(reply: RunKaishReply) -> OpStatusState {
    match reply {
        RunKaishReply::Completed(o) => OpStatusState::Completed(o),
        RunKaishReply::Rejected(r) => OpStatusState::Rejected(r),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::guarded_commit::fixtures::RepoFixture;

    fn table(fixture: &RepoFixture, req: &CommitRequest, profile: Profile) -> Arc<OpTable> {
        Arc::new(OpTable::with_git_account(
            Arc::clone(&fixture.workspace),
            ConfinementHandle::noop_for_tests(),
            req.run.workspace.clone(),
            req.run.generation.clone(),
            profile,
            1,
            None,
            fixture.account.clone(),
        ))
    }

    fn normal(req: &CommitRequest, op_id: &str, program: &str) -> RunKaishRequest {
        RunKaishRequest {
            op_id: op_id.into(),
            program: program.into(),
            read_only: true,
            timeout_ms: 5_000,
            ..req.run.clone()
        }
    }

    fn tip(fixture: &RepoFixture) -> Option<String> {
        match std::fs::read_to_string(fixture.root.join(".git/refs/heads/main")) {
            Ok(oid) => Some(oid),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => panic!("could not read fixture ref: {err}"),
        }
    }

    fn assert_launch_rejected(outcome: StartOutcome, expected: RejectReason) {
        let StartOutcome::Immediate(RunKaishReply::Rejected(reject)) = outcome else {
            panic!("expected immediate launch rejection");
        };
        assert_eq!(reject.reason, expected);
    }

    fn assert_inspect_rejected(reply: InspectCommitReply, expected: RejectReason) {
        let InspectCommitReply::Rejected(reject) = reply else {
            panic!("expected inspection rejection");
        };
        assert_eq!(reject.reason, expected);
    }

    #[tokio::test]
    async fn guarded_commit_reconnect_and_exact_retry_use_same_outcome() {
        let fixture = RepoFixture::new();
        fixture.use_account_identity();
        fixture.stage(&[("sample.txt", b"staged sample\n")]);
        let req = fixture.request("Record sample");
        let table = table(&fixture, &req, Profile::Exec);

        let InspectCommitReply::Inspected(evidence) = table.inspect_commit(&req).await else {
            panic!("expected staged commit inspection");
        };
        assert_eq!(evidence.author_email, "account@example.com");
        assert_eq!(evidence.committer_email, evidence.author_email);
        assert!(evidence.added.lines().eq(["staged sample"]));
        assert_eq!(evidence.message, "Record sample\n");
        assert!(matches!(table.await_op(&req.run.op_id).await.state, OpStatusState::Unknown));
        assert!(tip(&fixture).is_none());

        let StartOutcome::Running(rx) = table.start_guarded_commit(req.clone(), evidence.fingerprint) else {
            panic!("expected guarded commit to start");
        };
        let retry = table.start_guarded_commit(req.clone(), evidence.fingerprint);
        drop(rx);
        let OpStatusState::Completed(outcome) = table.await_op(&req.run.op_id).await.state else {
            panic!("expected guarded commit outcome after dropping launch reply");
        };
        assert_eq!(outcome.exit_code, 0);
        let duplicate = match retry {
            StartOutcome::Immediate(reply) => Some(reply),
            StartOutcome::Running(mut rx) => wait_watch(&mut rx).await,
        };
        assert_eq!(duplicate, Some(RunKaishReply::Completed(outcome.clone())));
        let head = tip(&fixture);
        assert!(head.is_some());

        let StartOutcome::Immediate(recovered) = table.start_guarded_commit(req.clone(), evidence.fingerprint) else {
            panic!("expected exact retry to use cached outcome");
        };
        assert_eq!(recovered, RunKaishReply::Completed(outcome));
        assert_eq!(tip(&fixture), head);

        let mut wrong_proof = evidence.fingerprint;
        wrong_proof.digest[0] ^= 1;
        assert_launch_rejected(table.start_guarded_commit(req.clone(), wrong_proof), RejectReason::PolicyDenied);
        let mut changed = req.clone();
        changed.run.timeout_ms += 1;
        assert_launch_rejected(table.start_guarded_commit(changed, evidence.fingerprint), RejectReason::PolicyDenied);
        assert_launch_rejected(
            table.start(normal(&req, &req.run.op_id, "pwd")),
            RejectReason::PolicyDenied,
        );
    }

    #[tokio::test]
    async fn guarded_commit_uses_shared_capacity_without_aliasing_normal_ids() {
        let fixture = RepoFixture::new();
        let req = fixture.request("Record sample");
        let table = table(&fixture, &req, Profile::Exec);
        let proof = CommitFingerprint { version: 1, digest: [1; 32] };

        let normal_id = "20000000200000002000000020000000";
        let StartOutcome::Running(rx) = table.start(normal(&req, normal_id, "sleep 5")) else {
            panic!("expected normal op to start");
        };
        drop(rx);
        let inspection = table.inspect_commit(&req).await;
        let launch = table.start_guarded_commit(req.clone(), proof);
        let mut colliding = req.clone();
        colliding.run.op_id = normal_id.into();
        let active_collision = table.start_guarded_commit(colliding.clone(), proof);
        table.cancel(normal_id);
        table.await_op(normal_id).await;
        let cached_collision = table.start_guarded_commit(colliding, proof);

        assert_inspect_rejected(inspection, RejectReason::Busy);
        assert_launch_rejected(launch, RejectReason::Busy);
        assert_launch_rejected(active_collision, RejectReason::PolicyDenied);
        assert_launch_rejected(cached_collision, RejectReason::PolicyDenied);
        assert!(tip(&fixture).is_none());
    }

    #[tokio::test]
    async fn guarded_commit_requires_writable_binding_and_git_enabled() {
        let fixture = RepoFixture::new();
        fixture.stage(&[("sample.txt", b"staged sample\n")]);
        let req = fixture.request("Record sample");
        let proof = CommitFingerprint { version: 1, digest: [1; 32] };
        let read_only = table(&fixture, &req, Profile::ReadOnly);
        let mut no_git = table(&fixture, &req, Profile::Exec);
        Arc::get_mut(&mut no_git).unwrap().workspace = Arc::new(Workspace::open(&fixture.root, true).unwrap());
        for scoped in [read_only, no_git] {
            assert_inspect_rejected(scoped.inspect_commit(&req).await, RejectReason::PolicyDenied);
            assert_launch_rejected(scoped.start_guarded_commit(req.clone(), proof), RejectReason::PolicyDenied);
            assert!(matches!(scoped.await_op(&req.run.op_id).await.state, OpStatusState::Unknown));
        }

        let writable = table(&fixture, &req, Profile::Exec);
        let mut wrong = req.clone();
        wrong.run.generation = "g-other".into();
        assert_inspect_rejected(writable.inspect_commit(&wrong).await, RejectReason::WorkspaceMismatch);
        assert_launch_rejected(writable.start_guarded_commit(wrong, proof), RejectReason::WorkspaceMismatch);
        assert!(tip(&fixture).is_none());
    }
}
