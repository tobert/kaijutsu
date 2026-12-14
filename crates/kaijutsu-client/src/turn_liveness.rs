//! Reconcile the kernel's context listings with the turn event stream.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use kaijutsu_types::{ContextId, TurnId};

use crate::{ContextInfo, ServerEvent};

/// Capture immediately before requesting a listing. Only local ordering matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ListingStart(Instant);

impl Default for ListingStart {
    fn default() -> Self {
        Self(Instant::now())
    }
}

#[derive(Default)]
pub struct TurnLiveness {
    /// An empty set marks a local submit awaiting its admission event.
    observed: HashMap<ContextId, HashSet<TurnId>>,
    changed: HashMap<ContextId, ListingStart>,
    latest: Option<ListingStart>,
}

impl TurnLiveness {
    /// Only an observed start or submission arms the quit warning.
    pub fn observed(&self, id: ContextId) -> bool {
        self.observed.contains_key(&id)
    }

    pub fn any_observed(&self) -> bool {
        !self.observed.is_empty()
    }

    pub fn submitted(&mut self, id: ContextId, rows: &mut [ContextInfo]) -> bool {
        let was_running = self.observed(id);
        self.observed.entry(id).or_default();
        self.update(id, rows, was_running)
    }

    /// Apply a server event, returning whether the display or controls changed.
    pub fn observe(&mut self, event: &ServerEvent, rows: &mut [ContextInfo]) -> bool {
        match *event {
            ServerEvent::TurnStarted { context_id, turn_id, .. } => {
                let was_running = self.observed(context_id);
                self.observed.entry(context_id).or_default().insert(turn_id);
                self.update(context_id, rows, was_running)
            }
            ServerEvent::TurnCompleted { context_id, turn_id, .. }
            | ServerEvent::TurnFailed { context_id, turn_id, .. } => {
                let was_running = self.observed(context_id);
                if let Some(ids) = self.observed.get_mut(&context_id) {
                    ids.remove(&turn_id);
                    if ids.is_empty() {
                        self.observed.remove(&context_id);
                    }
                }
                self.update(context_id, rows, was_running)
            }
            ServerEvent::Reconnected => self.forget(rows),
            _ => false,
        }
    }

    fn update(&mut self, id: ContextId, rows: &mut [ContextInfo], was_running: bool) -> bool {
        // Even a completion with no visible start can overtake a listing.
        self.changed.insert(id, ListingStart::default());
        let running = self.observed(id);
        let mut changed = running != was_running;
        if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
            changed |= row.hud.turn_in_flight != running;
            row.hud.turn_in_flight = running;
        }
        changed
    }

    /// Reject out-of-order responses. Keep unrelated row updates when a turn
    /// changed during the request, and let the next listing repair missed ends.
    pub fn reconcile(&mut self, start: ListingStart, rows: &mut [ContextInfo]) -> bool {
        if self.latest.is_some_and(|last| start < last) {
            return false;
        }
        self.latest = Some(start);
        self.changed.retain(|_, change| *change >= start);
        for row in rows {
            if self.changed.contains_key(&row.id) {
                row.hud.turn_in_flight = self.observed(row.id);
            } else if !row.hud.turn_in_flight {
                self.observed.remove(&row.id);
            }
        }
        true
    }

    /// A polled block status older than a turn event cannot clear its warning.
    pub fn changed_since_listing(&self, id: ContextId) -> bool {
        self.changed.contains_key(&id)
    }

    pub fn forget(&mut self, rows: &mut [ContextInfo]) -> bool {
        let mut had = self.any_observed();
        self.observed.clear();
        self.changed.clear();
        self.latest = Some(ListingStart::default());
        for row in rows {
            had |= std::mem::take(&mut row.hud.turn_in_flight);
        }
        had
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_liveness_rejects_out_of_order_and_pre_gap_listings() {
        let mut turns = TurnLiveness::default();
        let earlier = ListingStart::default();
        let later = ListingStart(earlier.0 + std::time::Duration::from_secs(1));
        assert!(turns.reconcile(later, &mut []));
        assert!(!turns.reconcile(earlier, &mut []));
        let mut turns = TurnLiveness::default();
        turns.forget(&mut []);
        assert!(!turns.reconcile(earlier, &mut []));
    }
}
