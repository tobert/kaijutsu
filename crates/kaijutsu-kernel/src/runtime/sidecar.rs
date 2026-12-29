//! Sidecar driver registry for client-placed contexts (`driver/<ctx>`).
//!
//! A sidecar process attaches as a peer under `driver/<full-32-hex-context-id>`
//! and takes ownership of driving turns for one `ContextPlacement::Client`
//! context. The kernel keeps sequencing turn admission, interrupt state,
//! `TurnLease`, and `ContextAdmission`, while releasing the runtime worker
//! slot immediately so waiting on the external ACP agent never pins a worker.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};
use std::sync::atomic::Ordering;
use std::time::Duration;

use kaijutsu_types::{BlockId, ContextId, PrincipalId, TurnId, now_millis};
use tokio_util::sync::CancellationToken;

use crate::Kernel;
use crate::flows::TurnOrigin;
use crate::kernel_db::KernelDb;
use crate::peers::PeerError;
use super::admission::ContextAdmission;
use super::interrupt::ContextInterruptState;
use super::turn_request::{TurnRequest, report_failure};
use super::turn_state::TurnLease;

/// Pending or active effort instruction queued for a sidecar context by
/// `kj drive --effort` or `kj drive --reset-effort`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidecarEffort {
    Set {
        level: String,
        expires_at_ms: Option<i64>,
    },
    Reset,
}

/// Snapshot returned to `kj session claim-turn` when a turn is waiting or
/// running on the sidecar's context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimedTurn {
    pub turn_id: TurnId,
    pub after_block_key: String,
    pub origin: TurnOrigin,
    pub effort: Option<String>,
    pub reset_effort: bool,
}

/// Outcome returned by `kj session wait-interrupt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitInterruptOutcome {
    pub interrupted: bool,
    pub immediate: bool,
    pub keep_held_asks: bool,
    pub settled: bool,
}

/// Active turn state held in [`SidecarRegistry`] while the sidecar drives it.
struct ActiveSidecarTurn {
    lease: TurnLease,
    admission: ContextAdmission,
    request: TurnRequest,
    origin: TurnOrigin,
    settled: CancellationToken,
    claimed: bool,
    effort: Option<String>,
    reset_effort: bool,
    kernel: Weak<Kernel>,
}

/// Handles removed by [`SidecarRegistry::take_turn_for_settle`].
pub(crate) struct SettledTurn {
    pub lease: TurnLease,
    pub admission: ContextAdmission,
    pub request: TurnRequest,
    pub origin: TurnOrigin,
}

/// Turn orphaned when its driver peer detached or disconnected.
pub(crate) struct OrphanedSidecarTurn {
    pub lease: TurnLease,
    pub admission: ContextAdmission,
    pub request: TurnRequest,
    pub origin: TurnOrigin,
    pub kernel: Weak<Kernel>,
}

impl OrphanedSidecarTurn {
    /// Drop the lease and admission, then record the failure block and
    /// publish `TurnFlow::Failed` when the kernel and tokio runtime are alive.
    pub(crate) fn report_disconnect(self) {
        let Self { lease, admission, request, origin, kernel } = self;
        let turn_id = lease.id();
        drop(admission);
        drop(lease);
        let Some(kernel) = kernel.upgrade() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            report_failure(
                &kernel,
                turn_id,
                &request,
                origin,
                "sidecar driver disconnected during turn".to_string(),
            );
        } else {
            // Best-effort outside a tokio runtime (e.g., synchronous teardown tests):
            // avoid panicking in `report_failure`'s `tokio::spawn` for the `done` verb.
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Stream,
                severity: kaijutsu_types::ErrorSeverity::Error,
                code: None,
                detail: Some("turn failed to run for this context: sidecar driver disconnected during turn".to_string()),
                span: None,
                source_kind: None,
            };
            let _ = kernel.blocks().insert_error_block_as(
                request.context_id,
                &request.after_block_id,
                &payload,
                payload.summary_line(),
                Some(request.principal_id),
            );
            kernel.turn_flows().publish(crate::flows::TurnFlow::Failed {
                turn_id,
                context_id: request.context_id,
                principal_id: request.principal_id,
                error: "sidecar driver disconnected during turn".to_string(),
                origin,
            });
        }
    }
}

struct DriverEntry {
    peer_key: String,
    attach_id: u64,
    principal: PrincipalId,
    turns: VecDeque<ActiveSidecarTurn>,
    pending_effort: Option<SidecarEffort>,
}

#[derive(Default)]
struct SidecarInner {
    drivers: HashMap<ContextId, DriverEntry>,
    settled_anchors: HashMap<ContextId, BlockId>,
}

/// Sync-locked registry of attached `driver/<ctx>` sidecars.
///
/// Lock ordering when combined with `Kernel::peers`: always lock `peers`
/// before `sidecars`, never hold either lock across an `.await`, and drop both
/// before calling [`OrphanedSidecarTurn::report_disconnect`].
#[derive(Default)]
pub struct SidecarRegistry {
    inner: parking_lot::Mutex<SidecarInner>,
}

impl SidecarRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check whether `peer_key` may attach as driver for `context_id`.
    ///
    /// A reconnect reusing the same `peer_key` replaces the attach token
    /// cleanly; a different `peer_key` is refused while the context is held.
    pub fn check_can_attach(&self, context_id: ContextId, peer_key: &str) -> Result<(), PeerError> {
        let inner = self.inner.lock();
        if let Some(existing) = inner.drivers.get(&context_id)
            && existing.peer_key != peer_key
        {
            return Err(PeerError::DriverHeld {
                context: context_id.to_hex(),
            });
        }
        Ok(())
    }

    /// Register or replace the driver peer for `context_id`.
    ///
    /// Same `peer_key` updates `attach_id` (and `principal`) in place without
    /// dropping an active turn or pending `--for` effort span.
    pub fn register(
        &self,
        context_id: ContextId,
        peer_key: String,
        attach_id: u64,
        principal: PrincipalId,
    ) -> Result<(), PeerError> {
        let mut inner = self.inner.lock();
        if let Some(existing) = inner.drivers.get_mut(&context_id) {
            if existing.peer_key != peer_key {
                return Err(PeerError::DriverHeld {
                    context: context_id.to_hex(),
                });
            }
            existing.attach_id = attach_id;
            existing.principal = principal;
            return Ok(());
        }
        inner.drivers.insert(
            context_id,
            DriverEntry {
                peer_key,
                attach_id,
                principal,
                turns: VecDeque::new(),
                pending_effort: None,
            },
        );
        Ok(())
    }

    /// Handle peer removal matching `(peer_key, attach_id)`.
    ///
    /// Removes the driver entry and cancels `settled` on every active/queued
    /// turn, returning them so the caller can drop its locks before reporting
    /// the disconnect failures.
    pub(crate) fn on_peer_detached(
        &self,
        peer_key: &str,
        attach_id: u64,
    ) -> Vec<OrphanedSidecarTurn> {
        let mut inner = self.inner.lock();
        let Some(ctx) = inner
            .drivers
            .iter()
            .find(|(_, entry)| entry.peer_key == peer_key && entry.attach_id == attach_id)
            .map(|(ctx, _)| *ctx)
        else {
            return Vec::new();
        };
        let Some(entry) = inner.drivers.remove(&ctx) else {
            return Vec::new();
        };
        entry
            .turns
            .into_iter()
            .map(|active| {
                active.settled.cancel();
                OrphanedSidecarTurn {
                    lease: active.lease,
                    admission: active.admission,
                    request: active.request,
                    origin: active.origin,
                    kernel: active.kernel,
                }
            })
            .collect()
    }

    /// Whether a sidecar driver is currently attached to `context_id`.
    pub fn is_attached(&self, context_id: ContextId) -> bool {
        self.inner.lock().drivers.contains_key(&context_id)
    }

    /// Whether `principal` owns the currently attached sidecar driver for `context_id`.
    /// Unlike [`Self::is_driver_principal`], returns `false` when no driver is attached.
    pub fn is_attached_driver_principal(&self, context_id: ContextId, principal: PrincipalId) -> bool {
        self.inner
            .lock()
            .drivers
            .get(&context_id)
            .is_some_and(|entry| entry.principal == principal)
    }

    /// Whether `principal` may call sidecar-only verbs on `context_id`: either
    /// the attached driver's principal, or `context_id`'s live lineage root
    /// holding a live root character sheet.
    pub fn is_driver_principal(
        &self,
        db: &KernelDb,
        context_id: ContextId,
        principal: PrincipalId,
    ) -> bool {
        let attached_match = self
            .inner
            .lock()
            .drivers
            .get(&context_id)
            .is_some_and(|entry| entry.principal == principal);
        if attached_match {
            return true;
        }
        matches!(db.live_lineage_root(context_id), Ok(Some(root)) if root == principal)
            && matches!(
                db.get_character(principal),
                Ok(Some(sheet)) if sheet.root && sheet.retired_at.is_none()
            )
    }

    /// Replace the pending effort instruction for an attached sidecar context,
    /// returning the previous value so a failed admission can roll it back.
    pub fn swap_pending_effort(
        &self,
        context_id: ContextId,
        effort: Option<SidecarEffort>,
    ) -> Result<Option<SidecarEffort>, String> {
        let mut inner = self.inner.lock();
        let entry = inner.drivers.get_mut(&context_id).ok_or_else(|| {
            format!(
                "context '{}' has no attached sidecar driver",
                context_id.short()
            )
        })?;
        Ok(std::mem::replace(&mut entry.pending_effort, effort))
    }

    /// Record the trigger block ID of the most recently settled (non-failed) turn.
    pub fn record_settled_anchor(&self, context_id: ContextId, after_block_id: BlockId) {
        self.inner.lock().settled_anchors.insert(context_id, after_block_id);
    }

    /// Return the trigger block ID of the most recently settled (non-failed) turn, if any.
    pub fn last_settled_after_block(&self, context_id: ContextId) -> Option<BlockId> {
        self.inner.lock().settled_anchors.get(&context_id).copied()
    }

    /// Park an admitted turn in the FIFO queue for `context_id`.
    ///
    /// The runtime worker slot can be released immediately while the lease and
    /// admission remain held until the sidecar claims and settles the turn,
    /// an unclaimed turn is pre-interrupted, or the driver disconnects.
    /// Consumes a one-turn effort override or reads an unexpired `--for` span.
    pub(crate) fn admit_turn(
        &self,
        kernel: &Arc<Kernel>,
        lease: TurnLease,
        admission: ContextAdmission,
        request: TurnRequest,
        origin: TurnOrigin,
    ) -> Result<(), String> {
        let mut inner = self.inner.lock();
        let entry = inner.drivers.get_mut(&request.context_id).ok_or_else(|| {
            format!(
                "context '{}' has no attached sidecar driver",
                request.context_id.short()
            )
        })?;
        let now_ms = now_millis() as i64;
        let (effort, reset_effort) = take_effort_for_turn(&mut entry.pending_effort, now_ms);
        entry.turns.push_back(ActiveSidecarTurn {
            lease,
            admission,
            request,
            origin,
            settled: CancellationToken::new(),
            claimed: false,
            effort,
            reset_effort,
            kernel: Arc::downgrade(kernel),
        });
        Ok(())
    }

    /// Claim the front unclaimed turn for `context_id`, if any. Any unclaimed
    /// queued turns that were already interrupted are cancelled and settled
    /// first. Once claimed, subsequent calls return `None` until the front
    /// turn settles or faults.
    pub fn claim_turn(&self, context_id: ContextId) -> Option<ClaimedTurn> {
        let (claimed, cancelled) = {
            let mut inner = self.inner.lock();
            let entry = inner.drivers.get_mut(&context_id)?;
            let cancelled = drain_interrupted_unclaimed_front(&mut entry.turns);
            let claimed = match entry.turns.front_mut() {
                Some(turn) if !turn.claimed => {
                    turn.claimed = true;
                    Some(ClaimedTurn {
                        turn_id: turn.lease.id(),
                        after_block_key: turn.request.after_block_id.to_key(),
                        origin: turn.origin,
                        effort: turn.effort.clone(),
                        reset_effort: turn.reset_effort,
                    })
                }
                _ => None,
            };
            (claimed, cancelled)
        };
        finish_pre_interrupted_turns(cancelled);
        claimed
    }

    /// Active front turn id currently claimed or queued on `context_id`, if any.
    pub fn active_turn_id(&self, context_id: ContextId) -> Option<TurnId> {
        self.inner
            .lock()
            .drivers
            .get(&context_id)?
            .turns
            .front()
            .map(|t| t.lease.id())
    }

    /// Fetch the interrupt state and settled token for an active or queued turn.
    pub(crate) fn active_turn_for_wait(
        &self,
        context_id: ContextId,
        turn_id: TurnId,
    ) -> Option<(Arc<ContextInterruptState>, CancellationToken)> {
        let inner = self.inner.lock();
        let turn = inner
            .drivers
            .get(&context_id)?
            .turns
            .iter()
            .find(|t| t.lease.id() == turn_id)?;
        Some((turn.lease.interrupt(), turn.settled.clone()))
    }

    /// Wait until `turn_id` is interrupted, settles, or `timeout` elapses.
    pub async fn wait_interrupt(
        &self,
        context_id: ContextId,
        turn_id: TurnId,
        timeout: Duration,
    ) -> WaitInterruptOutcome {
        let Some((interrupt, settled)) = self.active_turn_for_wait(context_id, turn_id) else {
            return WaitInterruptOutcome {
                interrupted: false,
                immediate: false,
                keep_held_asks: false,
                settled: true,
            };
        };

        let snapshot = |interrupt: &ContextInterruptState, settled: &CancellationToken| {
            if interrupt.cancel.is_cancelled() {
                Some(WaitInterruptOutcome {
                    interrupted: true,
                    immediate: true,
                    keep_held_asks: false,
                    settled: settled.is_cancelled(),
                })
            } else if interrupt.stop_after_turn.load(Ordering::Relaxed) {
                Some(WaitInterruptOutcome {
                    interrupted: true,
                    immediate: false,
                    keep_held_asks: interrupt.keeps_held_asks(),
                    settled: settled.is_cancelled(),
                })
            } else if settled.is_cancelled() {
                Some(WaitInterruptOutcome {
                    interrupted: false,
                    immediate: false,
                    keep_held_asks: false,
                    settled: true,
                })
            } else {
                None
            }
        };

        if let Some(outcome) = snapshot(&interrupt, &settled) {
            return outcome;
        }

        tokio::select! {
            biased;
            _ = interrupt.cancel.cancelled() => WaitInterruptOutcome {
                interrupted: true,
                immediate: true,
                keep_held_asks: false,
                settled: settled.is_cancelled(),
            },
            _ = settled.cancelled() => WaitInterruptOutcome {
                interrupted: false,
                immediate: false,
                keep_held_asks: false,
                settled: true,
            },
            _ = interrupt.stop_waiting.cancelled() => {
                // `soft()` / `soft_keeping_asks()` set flags before cancelling `stop_waiting`.
                snapshot(&interrupt, &settled).unwrap_or(WaitInterruptOutcome {
                    interrupted: true,
                    immediate: false,
                    keep_held_asks: interrupt.keeps_held_asks(),
                    settled: settled.is_cancelled(),
                })
            }
            _ = tokio::time::sleep(timeout) => {
                snapshot(&interrupt, &settled).unwrap_or(WaitInterruptOutcome {
                    interrupted: false,
                    immediate: false,
                    keep_held_asks: false,
                    settled: false,
                })
            }
        }
    }

    /// Take the active turn matching `turn_id` so the caller can record usage,
    /// drop the lease and admission, and publish the terminal event.
    pub(crate) fn take_turn_for_settle(
        &self,
        context_id: ContextId,
        turn_id: TurnId,
    ) -> Result<SettledTurn, String> {
        let (active, cancelled) = {
            let mut inner = self.inner.lock();
            let entry = inner.drivers.get_mut(&context_id).ok_or_else(|| {
                format!(
                    "context '{}' has no attached sidecar driver",
                    context_id.short()
                )
            })?;
            match entry.turns.front() {
                Some(turn) if turn.lease.id() == turn_id => {}
                Some(turn) => {
                    return Err(format!(
                        "turn '{turn_id}' does not match active turn '{}'",
                        turn.lease.id()
                    ));
                }
                None => {
                    return Err(format!(
                        "context '{}' has no active sidecar turn to settle",
                        context_id.short()
                    ));
                }
            }
            let active = entry.turns.pop_front().expect("checked front above");
            active.settled.cancel();
            let cancelled = drain_interrupted_unclaimed_front(&mut entry.turns);
            (active, cancelled)
        };
        finish_pre_interrupted_turns(cancelled);
        Ok(SettledTurn {
            lease: active.lease,
            admission: active.admission,
            request: active.request,
            origin: active.origin,
        })
    }
}

fn drain_interrupted_unclaimed_front(
    turns: &mut VecDeque<ActiveSidecarTurn>,
) -> Vec<(ActiveSidecarTurn, bool)> {
    let mut cancelled = Vec::new();
    while turns.front().is_some_and(|t| !t.claimed) {
        let immediate = {
            let interrupt = turns.front().expect("checked front").lease.interrupt();
            if interrupt.cancel.is_cancelled() {
                Some(true)
            } else if interrupt.stop_after_turn.load(Ordering::Relaxed) {
                Some(false)
            } else {
                None
            }
        };
        let Some(imm) = immediate else { break };
        let turn = turns.pop_front().expect("checked front");
        turn.settled.cancel();
        cancelled.push((turn, imm));
    }
    cancelled
}

fn finish_pre_interrupted_turns(cancelled: Vec<(ActiveSidecarTurn, bool)>) {
    for (turn, immediate) in cancelled {
        let ActiveSidecarTurn { lease, admission, request, origin, settled, kernel, .. } = turn;
        let turn_id = lease.id();
        settled.cancel();
        drop(admission);
        drop(lease);
        if let Some(kernel) = kernel.upgrade() {
            kernel.turn_flows().publish(crate::flows::TurnFlow::Completed {
                turn_id,
                context_id: request.context_id,
                principal_id: request.principal_id,
                output_block_id: None,
                reason: crate::flows::TurnStopReason::Cancelled { immediate },
                origin,
            });
        }
    }
}

fn take_effort_for_turn(
    pending: &mut Option<SidecarEffort>,
    now_ms: i64,
) -> (Option<String>, bool) {
    match pending.as_ref() {
        None => (None, false),
        Some(SidecarEffort::Reset) => {
            *pending = None;
            (None, true)
        }
        Some(SidecarEffort::Set { level, expires_at_ms: None }) => {
            let level = level.clone();
            *pending = None;
            (Some(level), false)
        }
        Some(SidecarEffort::Set { level, expires_at_ms: Some(exp) }) => {
            if now_ms >= *exp {
                *pending = None;
                (None, false)
            } else {
                (Some(level.clone()), false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flows::TurnFlow;
    use crate::kj::test_helpers::*;
    use crate::peers::{DRIVER_NICK_PREFIX, PeerConfig, PeerError, peer_key};
    use kaijutsu_types::{BlockKind, ContentType, Role, Status};

    /// Set up a root person (`ann`), a client-placed context performed by
    /// `ext_agent` under `ann`, with one seed block.
    fn setup_client_ctx(
        d: &crate::kj::KjDispatcher,
        label: &str,
    ) -> (ContextId, PrincipalId, PrincipalId, kaijutsu_types::BlockId) {
        let ann = test_reviewer_principal();
        let root_ctx = register_root_context(d);
        let agent = PrincipalId::new();
        let ctx = register_context(d, Some(label), Some(root_ctx), agent);
        {
            let db = d.kernel_db().lock();
            db.assign_stand_in_character(root_ctx, ann).unwrap();
            db.set_character_root_ctx(ann, Some(root_ctx)).unwrap();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                created_at: now_millis() as i64,
                ..character_row(agent, format!("{label}-agent"))
            })
            .unwrap();
            db.write_context_character_client(ctx, agent, Some(root_ctx)).unwrap();
        }
        let blocks = d.block_store();
        blocks.create_document(ctx, crate::DocumentKind::Conversation, None).unwrap();
        let seed = blocks
            .insert_block_as(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "seed",
                Status::Done,
                ContentType::Plain,
                Some(ann),
            )
            .unwrap();
        (ctx, ann, agent, seed)
    }

    fn driver_cfg(ctx: ContextId, instance: &str, principal: Option<PrincipalId>) -> PeerConfig {
        PeerConfig {
            nick: format!("{DRIVER_NICK_PREFIX}{}", ctx.to_hex()),
            instance: instance.to_string(),
            principal,
        }
    }

    #[tokio::test]
    async fn attach_validates_target_authorization_and_exclusivity() {
        let d = test_dispatcher().await;
        let kernel = d.kernel();
        let (ctx, ann, agent, _seed) = setup_client_ctx(&d, "sidecar-auth");
        let kernel_ctx = register_context(&d, Some("native-ctx"), None, agent);
        let archived_ctx = setup_client_ctx(&d, "sidecar-archived").0;
        d.kernel_db().lock().archive_context(archived_ctx).unwrap();
        let stranger = PrincipalId::new();

        // Invalid formats and missing principal.
        for bad in [
            PeerConfig { nick: "driver/not-hex".into(), instance: "i".into(), principal: Some(ann) },
            PeerConfig { nick: format!("driver/{}", ctx.short()), instance: "i".into(), principal: Some(ann) },
            driver_cfg(ctx, "i", None),
            driver_cfg(kernel_ctx, "i", Some(agent)),
            driver_cfg(archived_ctx, "i", Some(ann)),
            driver_cfg(ctx, "i", Some(stranger)),
        ] {
            let err = kernel.attach_peer(bad).await.expect_err("invalid driver attach must fail");
            assert!(matches!(err, PeerError::InvalidDriverTarget { .. }), "{err}");
        }
        assert!(!kernel.sidecars().is_attached(ctx));

        // Agent performing the context may attach.
        let first = kernel.attach_peer(driver_cfg(ctx, "sidecar-a", Some(agent))).await.unwrap();
        assert!(kernel.sidecars().is_attached(ctx));

        // Different instance (even by the owning root principal) is refused with DriverHeld / NickHeld.
        let err = kernel
            .attach_peer(driver_cfg(ctx, "sidecar-b", Some(agent)))
            .await
            .expect_err("second driver instance must be refused");
        assert!(matches!(err, PeerError::DriverHeld { .. }), "{err}");

        // Detach by owner frees the slot for the live lineage root.
        kernel.detach_peer(&first.nick, agent).await.unwrap();
        assert!(!kernel.sidecars().is_attached(ctx));
        kernel.attach_peer(driver_cfg(ctx, "sidecar-root", Some(ann))).await.unwrap();
        assert!(kernel.sidecars().is_attached(ctx));
    }

    #[tokio::test]
    async fn reconnect_replaces_token_without_dropping_active_turn() {
        let d = test_dispatcher().await;
        let kernel = d.kernel();
        let (ctx, _ann, agent, seed) = setup_client_ctx(&d, "sidecar-reconnect");

        let p1 = kernel.attach_peer(driver_cfg(ctx, "sidecar-1", Some(agent))).await.unwrap();
        let key = peer_key(&p1.nick, &p1.instance);

        let admission = {
            let db = kernel.kernel_db().lock();
            ContextAdmission::acquire(&db, ctx).unwrap()
        };
        let lease = kernel.turns().begin(ctx);
        let turn_id = lease.id();
        kernel
            .sidecars()
            .admit_turn(
                kernel,
                lease,
                admission,
                TurnRequest {
                    context_id: ctx,
                    after_block_id: seed,
                    content: "hi".into(),
                    principal_id: agent,
                    continuation_epoch: None,
                    score: None,
                },
                TurnOrigin::Interactive,
            )
            .unwrap();

        let p2 = kernel.attach_peer(driver_cfg(ctx, "sidecar-1", Some(agent))).await.unwrap();
        assert_ne!(p1.attach_id, p2.attach_id);

        // Old connection teardown is a no-op and keeps the turn alive.
        assert!(!kernel.detach_peer_attachment(&key, p1.attach_id));
        assert!(kernel.sidecars().is_attached(ctx));
        assert!(kernel.turn_in_flight(ctx));
        let claimed = kernel.sidecars().claim_turn(ctx).expect("active turn survives reconnect");
        assert_eq!(claimed.turn_id, turn_id);
        assert!(kernel.sidecars().claim_turn(ctx).is_none(), "second claim_turn on same turn must return None");

        // New connection teardown detaches and faults the active turn.
        let mut failures = kernel.turn_flows().subscribe("turn.failed");
        assert!(kernel.detach_peer_attachment(&key, p2.attach_id));
        assert!(!kernel.sidecars().is_attached(ctx));
        assert!(!kernel.turn_in_flight(ctx));

        let ev = tokio::time::timeout(Duration::from_secs(2), failures.recv())
            .await
            .unwrap()
            .unwrap();
        match ev.payload {
            TurnFlow::Failed { turn_id: tid, context_id, error, .. } => {
                assert_eq!(tid, turn_id);
                assert_eq!(context_id, ctx);
                assert!(error.contains("sidecar driver disconnected during turn"), "{error}");
            }
            other => panic!("expected TurnFlow::Failed, got {other:?}"),
        }
        let errors: Vec<_> = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .filter(|b| b.status == Status::Error)
            .collect();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].content.contains("sidecar driver disconnected during turn"), "{}", errors[0].content);
    }

    #[tokio::test]
    async fn client_hold_ping_and_context_status_follow_driver_lifecycle() {
        let d = test_dispatcher().await;
        let kernel = d.kernel();
        let (ctx, ann, agent, _seed) = setup_client_ctx(&d, "sidecar-status");
        let root_ctx = d.kernel_db().lock().get_character(ann).unwrap().unwrap().root_ctx.unwrap();
        let base = caller_with_context(root_ctx);
        let ann_caller = crate::kj::KjCaller {
            inv: crate::invocation::Invocation { principal_id: ann, actor_id: ann, ..base.inv.clone() },
            ..base
        };

        // Detached: hold refuses, ping returns client_driven_ack, status reports client-driven.
        assert!(kernel.client_placement_hold(ctx).is_err());
        let ping_res = d.dispatch(&argv(&["ping", "sidecar-status"]), &ann_caller).await;
        assert!(ping_res.is_ok(), "{}", ping_res.message());
        let crate::kj::KjResult::Ok { data: Some(ping_data), .. } = &ping_res else {
            panic!("expected ping data: {ping_res:?}");
        };
        assert_eq!(ping_data["client_driven"], true);
        let st = d.dispatch(&argv(&["context", "status", "sidecar-status"]), &ann_caller).await;
        let crate::kj::KjResult::Ok { data: Some(st_data), .. } = &st else { panic!("{st:?}") };
        assert_eq!(st_data[0]["activity"], "client-driven");

        // Attached: hold passes, status reports idle.
        let peer = kernel.attach_peer(driver_cfg(ctx, "sidecar-st", Some(agent))).await.unwrap();
        assert!(kernel.client_placement_hold(ctx).is_ok());
        let st = d.dispatch(&argv(&["context", "status", "sidecar-status"]), &ann_caller).await;
        let crate::kj::KjResult::Ok { data: Some(st_data), .. } = &st else { panic!("{st:?}") };
        assert_eq!(st_data[0]["activity"], "idle");

        // Ping now admits a real turn and status reports running.
        let ping_res = d.dispatch(&argv(&["ping", "sidecar-status"]), &ann_caller).await;
        assert!(ping_res.is_ok(), "{}", ping_res.message());
        let crate::kj::KjResult::Ok { data: Some(ping_data), .. } = &ping_res else {
            panic!("expected ping data: {ping_res:?}");
        };
        assert!(ping_data.get("client_driven").is_none(), "{ping_data}");

        // Wait for the runtime worker to park the turn in SidecarRegistry.
        let claimed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(c) = kernel.sidecars().claim_turn(ctx) {
                    return c;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ping should admit a claimable sidecar turn");
        assert_eq!(claimed.origin, TurnOrigin::Autonomous);

        let st = d.dispatch(&argv(&["context", "status", "sidecar-status"]), &ann_caller).await;
        let crate::kj::KjResult::Ok { data: Some(st_data), .. } = &st else { panic!("{st:?}") };
        assert_eq!(st_data[0]["activity"], "running");

        // Detach restores client-driven and clears turn_in_flight.
        kernel.detach_peer(&peer.nick, agent).await.unwrap();
        assert!(kernel.client_placement_hold(ctx).is_err());
        let st = d.dispatch(&argv(&["context", "status", "sidecar-status"]), &ann_caller).await;
        let crate::kj::KjResult::Ok { data: Some(st_data), .. } = &st else { panic!("{st:?}") };
        assert_eq!(st_data[0]["activity"], "client-driven");
        assert_eq!(st_data[0]["turn_in_flight"], false);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn queued_turns_claim_fifo_and_auto_cancel_when_interrupted_before_claim() {
        let d = test_dispatcher().await;
        let kernel = d.kernel();
        let (ctx, _ann, agent, seed) = setup_client_ctx(&d, "sidecar-fifo");
        kernel.attach_peer(driver_cfg(ctx, "sidecar-q", Some(agent))).await.unwrap();

        let admit = |content: &str| {
            let admission = {
                let db = kernel.kernel_db().lock();
                ContextAdmission::acquire(&db, ctx).unwrap()
            };
            let lease = kernel.turns().begin(ctx);
            let tid = lease.id();
            kernel
                .sidecars()
                .admit_turn(
                    kernel,
                    lease,
                    admission,
                    TurnRequest {
                        context_id: ctx,
                        after_block_id: seed,
                        content: content.into(),
                        principal_id: agent,
                        continuation_epoch: None,
                        score: None,
                    },
                    TurnOrigin::Autonomous,
                )
                .unwrap();
            tid
        };

        let t1 = admit("first");
        let t2 = admit("second");
        let t3 = admit("third");

        // First claim gets t1 only; second claim returns None until t1 settles.
        assert_eq!(kernel.sidecars().claim_turn(ctx).unwrap().turn_id, t1);
        assert!(kernel.sidecars().claim_turn(ctx).is_none());

        // Interrupting while t1 is running marks t1, t2, t3; settling t1 drains
        // pre-interrupted unclaimed t2 and t3 automatically.
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        assert!(kernel.turns().interrupt(ctx, true));
        let settled = kernel.sidecars().take_turn_for_settle(ctx, t1).unwrap();
        drop(settled);

        let mut cancelled_ids = Vec::new();
        for _ in 0..2 {
            let ev = tokio::time::timeout(Duration::from_secs(2), completed.recv())
                .await
                .unwrap()
                .unwrap();
            if let TurnFlow::Completed {
                turn_id,
                reason: crate::flows::TurnStopReason::Cancelled { immediate: true },
                ..
            } = ev.payload
            {
                cancelled_ids.push(turn_id);
            }
        }
        assert_eq!(cancelled_ids, vec![t2, t3]);
        assert!(kernel.sidecars().claim_turn(ctx).is_none());
        assert!(!kernel.turn_in_flight(ctx));
    }
}
