//! Retry bookkeeping for change-feed recovery.
//!
//! A context's recovery (a fresh snapshot, or a new subscription plus
//! snapshot) is I/O the client cannot perform inside [`DocumentStore`], so the
//! caller spawns it and reports back. This tracker remembers what is in
//! flight, schedules a retry with exponential backoff when it fails, and picks
//! up entries that have no feed at all, so a failed recovery never leaves a
//! context frozen.
//!
//! Every request carries the recovery epoch it was made for. An entry whose
//! epoch moved on, or whose context left the store, is dropped; the newer
//! recovery owns the context.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use kaijutsu_types::ContextId;

use crate::DocumentStore;

/// Delay before the first retry; each further failure doubles it.
pub const RETRY_BASE: Duration = Duration::from_millis(500);

/// The longest wait between retries.
pub const RETRY_MAX: Duration = Duration::from_secs(30);

/// The delay after `failures` consecutive failures (`failures >= 1`).
pub fn retry_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    RETRY_BASE.saturating_mul(1 << doublings).min(RETRY_MAX)
}

/// Which recovery a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RehydrateKind {
    /// The feed receiver is still good; fetch a snapshot
    /// (`ActorHandle::fetch_context_snapshot`).
    Snapshot,
    /// The receiver is gone; subscribe and hydrate anew
    /// (`ActorHandle::hydrate_context`).
    Full,
}

/// One recovery the caller should start now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RehydrateRequest {
    pub context_id: ContextId,
    pub epoch: u64,
    pub kind: RehydrateKind,
}

#[derive(Debug)]
enum Phase {
    InFlight { failures: u32 },
    Waiting { failures: u32, due: Instant },
}

#[derive(Debug)]
struct Pending {
    epoch: u64,
    kind: RehydrateKind,
    phase: Phase,
}

/// What is being recovered, per context.
#[derive(Debug, Default)]
pub struct RehydrateTracker {
    pending: HashMap<ContextId, Pending>,
}

impl RehydrateTracker {
    /// The caller started a recovery for `context_id` at `epoch`.
    pub fn begin(&mut self, context_id: ContextId, epoch: u64, kind: RehydrateKind) {
        self.pending.insert(
            context_id,
            Pending {
                epoch,
                kind,
                phase: Phase::InFlight { failures: 0 },
            },
        );
    }

    /// A recovery is needed for `context_id` at `epoch` but cannot start yet
    /// (no connection to run it on); [`Self::poll`] returns it as soon as it
    /// is called with `now` or later.
    pub fn defer(&mut self, context_id: ContextId, epoch: u64, kind: RehydrateKind, now: Instant) {
        self.pending.insert(
            context_id,
            Pending {
                epoch,
                kind,
                phase: Phase::Waiting { failures: 0, due: now },
            },
        );
    }

    /// The recovery for `context_id` at `epoch` failed: retry after a backoff.
    /// A failure for an epoch that is no longer the tracked one is ignored.
    pub fn failed(&mut self, context_id: ContextId, epoch: u64, now: Instant) {
        let Some(p) = self.pending.get_mut(&context_id) else {
            return;
        };
        if p.epoch != epoch {
            return;
        }
        let failures = match p.phase {
            Phase::InFlight { failures } | Phase::Waiting { failures, .. } => failures + 1,
        };
        p.phase = Phase::Waiting {
            failures,
            due: now + retry_delay(failures),
        };
    }

    /// The recovery for `context_id` at `epoch` landed.
    pub fn finished(&mut self, context_id: ContextId, epoch: u64) {
        if self.pending.get(&context_id).is_some_and(|p| p.epoch == epoch) {
            self.pending.remove(&context_id);
        }
    }

    /// The recoveries to start now: retries whose backoff elapsed, and every
    /// store entry with no feed that nothing is recovering. Each returned
    /// request is marked in flight.
    pub fn poll(&mut self, store: &DocumentStore, now: Instant) -> Vec<RehydrateRequest> {
        self.pending
            .retain(|id, p| store.recovery_epoch(*id) == Some(p.epoch));
        let mut out = Vec::new();
        for (id, p) in self.pending.iter_mut() {
            if let Phase::Waiting { failures, due } = p.phase
                && due <= now
            {
                p.phase = Phase::InFlight { failures };
                out.push(RehydrateRequest {
                    context_id: *id,
                    epoch: p.epoch,
                    kind: p.kind,
                });
            }
        }
        for (id, entry) in store.iter() {
            if entry.feed.is_none() && !self.pending.contains_key(&id) {
                self.begin(id, entry.recovery_epoch, RehydrateKind::Full);
                out.push(RehydrateRequest {
                    context_id: id,
                    epoch: entry.recovery_epoch,
                    kind: RehydrateKind::Full,
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContextMirror, FeedEvent};
    use tokio::sync::mpsc;

    fn fed_store(c: ContextId) -> (DocumentStore, mpsc::Sender<FeedEvent>) {
        let (tx, rx) = mpsc::channel(8);
        let mut store = DocumentStore::default();
        store.install(c, ContextMirror::new(c), Some(rx), || "c".into());
        (store, tx)
    }

    #[test]
    fn retry_delay_doubles_then_caps() {
        assert_eq!(retry_delay(1), RETRY_BASE);
        assert_eq!(retry_delay(2), RETRY_BASE * 2);
        assert_eq!(retry_delay(3), RETRY_BASE * 4);
        assert_eq!(retry_delay(40), RETRY_MAX);
        assert_eq!(retry_delay(u32::MAX), RETRY_MAX);
    }

    #[test]
    fn a_failed_recovery_is_retried_after_its_backoff_with_the_same_epoch_and_kind() {
        let c = ContextId::new();
        let (store, _tx) = fed_store(c);
        let epoch = store.recovery_epoch(c).unwrap();
        let mut t = RehydrateTracker::default();
        let t0 = Instant::now();

        t.begin(c, epoch, RehydrateKind::Snapshot);
        assert!(t.poll(&store, t0).is_empty(), "in flight: nothing to start");
        t.failed(c, epoch, t0);
        assert!(t.poll(&store, t0).is_empty(), "backing off");
        assert!(t.poll(&store, t0 + retry_delay(1) - Duration::from_millis(1)).is_empty());
        assert_eq!(
            t.poll(&store, t0 + retry_delay(1)),
            vec![RehydrateRequest { context_id: c, epoch, kind: RehydrateKind::Snapshot }]
        );
        assert!(t.poll(&store, t0 + Duration::from_secs(600)).is_empty(), "retry is in flight, not repeated");

        t.failed(c, epoch, t0);
        assert!(
            t.poll(&store, t0 + retry_delay(2) - Duration::from_millis(1)).is_empty(),
            "a second consecutive failure waits longer"
        );
        assert_eq!(t.poll(&store, t0 + retry_delay(2)).len(), 1);
    }

    #[test]
    fn a_deferred_recovery_starts_at_the_next_poll() {
        let c = ContextId::new();
        let (store, _tx) = fed_store(c);
        let epoch = store.recovery_epoch(c).unwrap();
        let mut t = RehydrateTracker::default();
        let t0 = Instant::now();
        t.defer(c, epoch, RehydrateKind::Snapshot, t0);
        assert_eq!(
            t.poll(&store, t0),
            vec![RehydrateRequest { context_id: c, epoch, kind: RehydrateKind::Snapshot }]
        );
    }

    #[test]
    fn a_failure_for_a_superseded_epoch_is_ignored() {
        let c = ContextId::new();
        let (store, _tx) = fed_store(c);
        let epoch = store.recovery_epoch(c).unwrap();
        let mut t = RehydrateTracker::default();
        let t0 = Instant::now();
        t.begin(c, epoch, RehydrateKind::Snapshot);
        t.failed(c, epoch - 1, t0);
        assert!(t.poll(&store, t0 + Duration::from_secs(600)).is_empty());
    }

    #[test]
    fn a_retry_whose_epoch_moved_on_is_dropped() {
        let c = ContextId::new();
        let (mut store, _tx) = fed_store(c);
        let epoch = store.recovery_epoch(c).unwrap();
        let mut t = RehydrateTracker::default();
        let t0 = Instant::now();
        t.begin(c, epoch, RehydrateKind::Snapshot);
        t.failed(c, epoch, t0);
        let (tx2, rx2) = mpsc::channel(8);
        store.install(c, ContextMirror::new(c), Some(rx2), || "c".into());
        drop(tx2);
        assert!(
            t.poll(&store, t0 + Duration::from_secs(600)).is_empty(),
            "a newer install owns the context; the old retry must not clobber it"
        );
    }

    #[test]
    fn a_finished_recovery_is_forgotten() {
        let c = ContextId::new();
        let (store, _tx) = fed_store(c);
        let epoch = store.recovery_epoch(c).unwrap();
        let mut t = RehydrateTracker::default();
        let t0 = Instant::now();
        t.begin(c, epoch, RehydrateKind::Snapshot);
        t.failed(c, epoch, t0);
        t.finished(c, epoch);
        assert!(t.poll(&store, t0 + Duration::from_secs(600)).is_empty());
    }

    #[test]
    fn an_entry_with_no_feed_is_recovered_once_then_retried_after_a_failure() {
        let c = ContextId::new();
        let mut store = DocumentStore::default();
        store.install(c, ContextMirror::new(c), None, || "c".into());
        let epoch = store.recovery_epoch(c).unwrap();
        let mut t = RehydrateTracker::default();
        let t0 = Instant::now();

        assert_eq!(
            t.poll(&store, t0),
            vec![RehydrateRequest { context_id: c, epoch, kind: RehydrateKind::Full }],
            "an unfed entry is never recovered by its own feed, so the tracker starts it"
        );
        assert!(t.poll(&store, t0).is_empty(), "already in flight");
        t.failed(c, epoch, t0);
        assert!(t.poll(&store, t0).is_empty());
        assert_eq!(t.poll(&store, t0 + retry_delay(1)).len(), 1);
    }
}
