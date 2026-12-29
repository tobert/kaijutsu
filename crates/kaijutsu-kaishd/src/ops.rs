//! Bounded in-memory operation table for `kaijutsu-kaishd`.
//!
//! - Enforces fixed `max_concurrent_ops` with immediate `Rejected(Busy)`.
//! - Runs every admitted op on a dedicated 16 MiB worker thread (`RECOMMENDED_STACK_SIZE`)
//!   completely detached from `capnp-rpc`'s `LocalSet` and `Promise` drops, so a
//!   network bounce never aborts an in-flight op or starves keepalive pings.
//! - Retains a bounded FIFO recently-finished cache for `queryStatus` / `awaitOp`
//!   recovery after a same-`boot_id` reconnect.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use kaijutsu_confinement::ConfinementHandle;
use kaijutsu_types::kaishd::{
    FileEditReply, FileEditRequest, FileReadReply, FileReadRequest, FileWriteReply,
    FileWriteRequest, OpStatus, OpStatusState, Profile, ReadArtifactReply, ReadArtifactRequest,
    Reject, RejectReason, RunKaishReply, RunKaishRequest,
};
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::audit::Audit;
use crate::backend::execute_kaish;
use crate::mounts::Workspace;

const MAX_FINISHED_CACHE: usize = 64;

struct ActiveOp {
    cancel: CancellationToken,
    done_rx: watch::Receiver<Option<RunKaishReply>>,
}

struct TableInner {
    active: HashMap<String, ActiveOp>,
    finished: HashMap<String, RunKaishReply>,
    finished_order: VecDeque<String>,
}

pub(crate) struct OpTable {
    workspace: Arc<Workspace>,
    confinement: ConfinementHandle,
    workspace_label: String,
    generation: String,
    profile: Profile,
    max_concurrent_ops: usize,
    audit: Option<Arc<Audit>>,
    inner: Mutex<TableInner>,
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
        Self {
            workspace,
            confinement,
            workspace_label,
            generation,
            profile,
            max_concurrent_ops: (max_concurrent_ops.max(1)) as usize,
            audit,
            inner: Mutex::new(TableInner {
                active: HashMap::new(),
                finished: HashMap::new(),
                finished_order: VecDeque::new(),
            }),
        }
    }

    pub(crate) fn start(self: &Arc<Self>, req: RunKaishRequest) -> StartOutcome {
        let start = Instant::now();
        if req.workspace != self.workspace_label || req.generation != self.generation {
            if let Some(log) = &self.audit {
                log.request(start, &req.op_id, false, false);
            }
            return StartOutcome::Immediate(RunKaishReply::Rejected(Reject {
                reason: RejectReason::WorkspaceMismatch,
                message: "workspace or generation mismatch".into(),
            }));
        }

        let op_id = req.op_id.clone();
        let (done_tx, done_rx) = watch::channel(None);
        let cancel = CancellationToken::new();

        {
            let mut inner = self.inner.lock();
            if let Some(reply) = inner.finished.get(&op_id) {
                return StartOutcome::Immediate(reply.clone());
            }
            if let Some(existing) = inner.active.get(&op_id) {
                return StartOutcome::Running(existing.done_rx.clone());
            }
            if inner.active.len() >= self.max_concurrent_ops {
                if let Some(log) = &self.audit {
                    log.request(start, &op_id, false, false);
                }
                return StartOutcome::Immediate(RunKaishReply::Rejected(Reject {
                    reason: RejectReason::Busy,
                    message: format!(
                        "provider busy: max_concurrent_ops ({}) reached",
                        self.max_concurrent_ops
                    ),
                }));
            }
            inner.active.insert(
                op_id.clone(),
                ActiveOp {
                    cancel: cancel.clone(),
                    done_rx: done_rx.clone(),
                },
            );
        }

        let table = Arc::clone(self);
        let workspace = Arc::clone(&self.workspace);
        let confinement = self.confinement.clone();
        let profile = self.profile;
        let audit = self.audit.clone();

        let op_id_for_thread = op_id.clone();
        let done_tx_for_thread = done_tx.clone();
        let spawn_res = std::thread::Builder::new()
            .name(format!("kaishd-op-{}", &op_id[..op_id.len().min(8)]))
            .stack_size(kaish_kernel::RECOMMENDED_STACK_SIZE)
            .spawn(move || {
                let reply = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(execute_kaish(
                        workspace,
                        confinement,
                        profile,
                        req,
                        cancel,
                    )),
                    Err(e) => RunKaishReply::Rejected(Reject {
                        reason: RejectReason::PolicyDenied,
                        message: format!("failed to build worker runtime: {e}"),
                    }),
                };
                if let Some(log) = &audit {
                    let ok = matches!(
                        &reply,
                        RunKaishReply::Completed(o) if o.exit_code == 0
                    );
                    log.request(start, &op_id_for_thread, true, ok);
                }
                table.finish(&op_id_for_thread, reply, &done_tx_for_thread);
            });

        if let Err(e) = spawn_res {
            let reply = RunKaishReply::Rejected(Reject {
                reason: RejectReason::Busy,
                message: format!("failed to spawn op worker thread: {e}"),
            });
            self.finish(&op_id, reply.clone(), &done_tx);
            return StartOutcome::Immediate(reply);
        }

        StartOutcome::Running(done_rx)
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
            inner.active.remove(op_id);
            inner.finished.insert(op_id.to_string(), reply.clone());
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
                    reply_to_state(reply.clone())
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
                    state: reply_to_state(reply.clone()),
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
