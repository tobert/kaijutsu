use super::*;

/// A ceiling stop with everything clear continues.
fn clear() -> CeilingStop {
    CeilingStop {
        ceiling: true,
        continuations_spent: 0,
        timed_delivery: false,
        cancelled: false,
        stopping_after_turn: false,
    }
}

#[test]
fn a_clear_ceiling_stop_continues() {
    assert!(clear().continues());
}

#[test]
fn an_ordinary_ending_does_not_continue() {
    assert!(!CeilingStop { ceiling: false, ..clear() }.continues());
}

#[test]
fn the_budget_is_spent_at_the_bound() {
    assert!(
        CeilingStop {
            continuations_spent: MAX_OUTPUT_CEILING_CONTINUATIONS - 1,
            ..clear()
        }
        .continues()
    );
    assert!(
        !CeilingStop {
            continuations_spent: MAX_OUTPUT_CEILING_CONTINUATIONS,
            ..clear()
        }
        .continues()
    );
}

/// A beat waiting on this turn gets the truncated output now, not a better
/// one late: extra inferences would put slow work on the beat path.
#[test]
fn a_turn_a_beat_waits_on_does_not_continue() {
    assert!(!CeilingStop { timed_delivery: true, ..clear() }.continues());
}

#[test]
fn a_pending_interrupt_stops_the_continuation() {
    assert!(!CeilingStop { cancelled: true, ..clear() }.continues());
    assert!(!CeilingStop { stopping_after_turn: true, ..clear() }.continues());
}
