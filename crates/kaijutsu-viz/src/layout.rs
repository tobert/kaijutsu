//! Roster digits and explicit ring seats for the context picker.
//!
//! Active lists pins in digit order. Recent lists up to ten open contexts
//! by activity, including those beyond the last available digit. A digit is
//! a position in [`WellPlacement::slots`], never an index in either list.

/// Which ring a context is seated on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Band {
    /// Ring 0, explicit (`promoted_at` set).
    Active,
    /// Ring 1, automatic (most-recently-active open contexts).
    Recent,
}

impl Band {
    /// Numeric band index (`Active` = 0, `Recent` = 1).
    pub fn index(self) -> usize {
        match self {
            Band::Active => 0,
            Band::Recent => 1,
        }
    }
}

/// Both bands, top-down, matching [`Band::index`].
pub const ALL_BANDS: [Band; 2] = [Band::Active, Band::Recent];

/// Seats per ring (kept equal to `kaijutsu_types::RING_SLOTS`).
pub const RING_SLOTS: usize = 10;

/// Context descriptor used by [`assign_ring_seats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextLifecycle<Id> {
    pub id: Id,
    /// Unix-ms creation time (not read by `assign_ring_seats`; carried for callers).
    pub created_at: i64,
    /// Unix-ms conclusion time; concluded contexts go to the horizon.
    pub concluded_at: Option<i64>,
    /// Unix-ms timestamp of most recent block activity (recency key for `Recent`).
    pub last_activity_at: i64,
    /// Unix-ms explicit promotion; orders promotions without reserved digits.
    pub promoted_at: Option<i64>,
    /// Reserved digit, independent of other contexts' positions.
    pub pinned_slot: Option<u8>,
    /// Unix-ms explicit push to the horizon (takes precedence over `promoted_at`).
    pub demoted_at: Option<i64>,
}

/// Dense lists for browsing and a separate, possibly sparse digit map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WellPlacement<Id> {
    pub rings: [Vec<Id>; 2],
    pub horizon: Vec<Id>,
    pub slots: [Option<Id>; RING_SLOTS],
}

impl<Id: PartialEq> WellPlacement<Id> {
    /// Recent rows past the last free digit are still browsable.
    pub fn digit(&self, id: &Id) -> Option<usize> {
        self.slots.iter().position(|slot| slot.as_ref() == Some(id))
    }
}

/// Reserve explicit digits first. Older promotions take free digits in
/// promotion order; open recent contexts fill the remaining gaps by activity.
/// Demoted, unpromoted concluded and overflow contexts share the horizon.
pub fn assign_ring_seats<Id>(contexts: &[ContextLifecycle<Id>]) -> WellPlacement<Id>
where
    Id: Clone + std::fmt::Debug + Eq + Ord,
{
    let mut slots = std::array::from_fn(|_| None);
    let mut legacy = Vec::new();
    let mut auto_pool = Vec::new();
    let mut horizon = Vec::new();

    for c in contexts {
        debug_assert!(
            !(c.promoted_at.is_some() && c.demoted_at.is_some()),
            "context {:?} has both promoted_at and demoted_at set — the kernel \
             should clear one when it sets the other; demoted wins here",
            c.id
        );
        if c.demoted_at.is_some() {
            horizon.push(c);
        } else if let Some(pin) = c.pinned_slot
            && let Some(slot) = slots.get_mut(usize::from(pin))
            && slot.is_none()
        {
            *slot = Some(c.id.clone());
        } else if c.promoted_at.is_some() {
            legacy.push(c);
        } else if c.concluded_at.is_some() {
            horizon.push(c);
        } else {
            auto_pool.push(c);
        }
    }

    debug_assert!(legacy.len() <= RING_SLOTS, "legacy promotions exceed ACTIVE_RING_CAPACITY");
    legacy.sort_by_key(|c| (c.promoted_at, &c.id));
    let mut legacy = legacy.into_iter();
    for slot in slots.iter_mut().filter(|s| s.is_none()) {
        *slot = legacy.next().map(|c| c.id.clone());
    }
    horizon.extend(legacy);
    let active = slots.iter().flatten().cloned().collect();

    auto_pool.sort_by_key(|c| (std::cmp::Reverse(c.last_activity_at), &c.id));
    horizon.extend(auto_pool.drain(auto_pool.len().min(RING_SLOTS)..));
    for (slot, c) in slots.iter_mut().filter(|s| s.is_none()).zip(&auto_pool) {
        *slot = Some(c.id.clone());
    }
    let recent = auto_pool.into_iter().map(|c| c.id.clone()).collect();
    horizon.sort_by_key(|c| (std::cmp::Reverse(c.last_activity_at), &c.id));
    let horizon = horizon.into_iter().map(|c| c.id.clone()).collect();

    WellPlacement { rings: [active, recent], horizon, slots }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn auto_ctx(id: u32, activity: i64, concluded: bool) -> ContextLifecycle<u32> {
        ContextLifecycle {
            id,
            created_at: 0,
            concluded_at: if concluded { Some(activity) } else { None },
            last_activity_at: activity,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
        }
    }

    fn promoted_ctx(id: u32, promoted_at: i64) -> ContextLifecycle<u32> {
        ContextLifecycle {
            id,
            created_at: 0,
            concluded_at: None,
            last_activity_at: 0,
            promoted_at: Some(promoted_at),
            pinned_slot: None,
            demoted_at: None,
        }
    }

    fn demoted_ctx(id: u32, demoted_at: i64) -> ContextLifecycle<u32> {
        ContextLifecycle {
            id,
            created_at: 0,
            concluded_at: None,
            last_activity_at: 0,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: Some(demoted_at),
        }
    }

    // ── Band::index / ALL_BANDS ─────────────────────────────────────────────

    #[test]
    fn band_index_is_top_to_bottom() {
        assert_eq!(Band::Active.index(), 0, "Active is the top ring");
        assert_eq!(Band::Recent.index(), 1, "Recent is the lower ring");
    }

    /// The load-bearing invariant, not a restatement of the constant:
    /// [`WellPlacement::rings`] and every geometry consumer in `card.rs` index
    /// by [`Band::index`], while several of them *walk* [`ALL_BANDS`] in array
    /// order. Let those two disagree and cards silently seat on the wrong
    /// ring. This is the only thing standing between them.
    #[test]
    fn all_bands_walks_in_band_index_order() {
        for (i, band) in ALL_BANDS.iter().enumerate() {
            assert_eq!(
                band.index(),
                i,
                "ALL_BANDS[{i}] is {band:?}, but its index() says {}",
                band.index()
            );
        }
    }

    /// …and the other half of that pairing: `rings` is a fixed-size array, so
    /// a new [`Band`] variant that nobody widened it for would `panic` on
    /// `rings[band.index()]` at runtime rather than fail to compile.
    #[test]
    fn the_rings_array_has_a_slot_for_every_band() {
        let placement = assign_ring_seats::<u32>(&[]);
        assert_eq!(placement.rings.len(), ALL_BANDS.len());
    }

    // ── Empty input ──────────────────────────────────────────────────────────

    #[test]
    fn empty_input_yields_empty_everything() {
        let placement = assign_ring_seats::<u32>(&[]);
        for ring in &placement.rings {
            assert!(ring.is_empty());
        }
        assert!(placement.horizon.is_empty());
    }

    // ── Rule 1: demoted → past the horizon ───────────────────────────────────

    #[test]
    fn demoted_contexts_go_past_the_horizon_never_onto_a_ring() {
        let contexts = vec![demoted_ctx(1, 100), demoted_ctx(2, 300), demoted_ctx(3, 200)];
        let placement = assign_ring_seats(&contexts);
        for ring in &placement.rings {
            assert!(ring.is_empty(), "a demoted context takes no ring seat");
        }
        let mut horizoned = placement.horizon.clone();
        horizoned.sort();
        assert_eq!(horizoned, vec![1, 2, 3], "all three fall past the horizon");
    }

    #[test]
    fn a_demoted_context_is_horizoned_however_recently_active_it_is() {
        // Recency does not rescue a demotion: the explicit push-away wins over
        // the auto pool's recency ranking, exactly as `d` promises.
        let mut demoted = demoted_ctx(1, 10);
        demoted.last_activity_at = 9_999;
        let contexts = vec![demoted, auto_ctx(2, 1, false)];
        let placement = assign_ring_seats(&contexts);
        assert_eq!(placement.rings[Band::Recent.index()], vec![2]);
        assert_eq!(placement.horizon, vec![1]);
    }

    // ── Rule 2: Active ───────────────────────────────────────────────────────

    #[test]
    fn reserved_digits_take_precedence_over_legacy_promote_order() {
        let contexts = vec![
            ContextLifecycle { pinned_slot: Some(7), ..promoted_ctx(1, 10) },
            ContextLifecycle { pinned_slot: Some(1), ..promoted_ctx(2, 20) },
            promoted_ctx(5, 30), promoted_ctx(4, 30), promoted_ctx(3, 40),
            auto_ctx(6, 400, false), auto_ctx(7, 500, false),
        ];
        let placement = assign_ring_seats(&contexts);
        assert_eq!(placement.rings[Band::Active.index()], [4, 2, 5, 3, 1]);
        assert_eq!(placement.rings[Band::Recent.index()], [7, 6]);
        assert_eq!(placement.slots, [Some(4), Some(2), Some(5), Some(3), Some(7), Some(6), None, Some(1), None, None]);
    }

    #[test]
    fn recent_fills_gaps_without_renumbering_a_sparse_pin() {
        let high = ContextLifecycle { pinned_slot: Some(7), ..promoted_ctx(1, 100) };
        let low = ContextLifecycle { pinned_slot: Some(0), ..promoted_ctx(2, 200) };
        let review = auto_ctx(3, 300, false);
        let both = assign_ring_seats(&[high.clone(), low, review.clone()]);
        assert_eq!(both.slots, [Some(2), Some(3), None, None, None, None, None, Some(1), None, None]);
        let one = assign_ring_seats(&[high, review]);
        assert_eq!(one.digit(&1), Some(7));
        assert_eq!(one.digit(&3), Some(0));
    }

    #[test]
    fn active_orders_append_order_ascending_promoted_at() {
        let contexts = vec![promoted_ctx(1, 300), promoted_ctx(2, 100), promoted_ctx(3, 200)];
        let placement = assign_ring_seats(&contexts);
        assert_eq!(
            placement.rings[Band::Active.index()],
            vec![2, 3, 1],
            "promoted_at ascending: first promoted holds seat 0"
        );
    }

    /// Seat stability: re-sorting/reordering the *input* array must not change
    /// the seat order — it's derived purely from `promoted_at`, not array
    /// position.
    #[test]
    fn active_seat_order_is_stable_under_input_reordering() {
        let forward = vec![promoted_ctx(1, 100), promoted_ctx(2, 200), promoted_ctx(3, 300)];
        let mut reversed = forward.clone();
        reversed.reverse();
        let mut shuffled = forward.clone();
        shuffled.swap(0, 2);

        let a = assign_ring_seats(&forward).rings[Band::Active.index()].clone();
        let b = assign_ring_seats(&reversed).rings[Band::Active.index()].clone();
        let c = assign_ring_seats(&shuffled).rings[Band::Active.index()].clone();

        assert_eq!(a, vec![1, 2, 3]);
        assert_eq!(a, b, "seat order survives a fully-reversed input");
        assert_eq!(a, c, "seat order survives an arbitrary input shuffle");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "ACTIVE_RING_CAPACITY")]
    fn promoted_overflow_trips_the_debug_assert() {
        let contexts: Vec<ContextLifecycle<u32>> =
            (1..=(RING_SLOTS as u32 + 1)).map(|i| promoted_ctx(i, i as i64)).collect();
        assign_ring_seats(&contexts);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "has both promoted_at and demoted_at set")]
    fn both_stamps_set_trips_the_debug_assert() {
        let pathological = ContextLifecycle {
            id: 1u32,
            created_at: 0,
            concluded_at: None,
            last_activity_at: 0,
            promoted_at: Some(1),
            pinned_slot: None,
            demoted_at: Some(1),
        };
        assign_ring_seats(&[pathological]);
    }

    // ── Rule 3: auto pool (Recent / horizon) ─────────────────────────────────

    #[test]
    fn recent_orders_most_recently_active_first() {
        let contexts = vec![auto_ctx(1, 100, false), auto_ctx(2, 300, false), auto_ctx(3, 200, false)];
        let placement = assign_ring_seats(&contexts);
        assert_eq!(placement.rings[Band::Recent.index()], vec![2, 3, 1]);
        assert!(placement.horizon.is_empty());
    }

    #[test]
    fn concluded_goes_past_the_horizon_however_recent_it_is() {
        // id 1 is concluded and the MOST recently active — concluded work is
        // finished work, so it leaves the rings entirely rather than sinking
        // one ring (the old `Bumped` behaviour).
        let contexts = vec![
            auto_ctx(1, 500, true),  // concluded, most recent -> horizon
            auto_ctx(2, 300, false), // open -> Recent
            auto_ctx(3, 400, false), // open -> Recent
        ];
        let placement = assign_ring_seats(&contexts);
        assert_eq!(
            placement.rings[Band::Recent.index()],
            vec![3, 2],
            "Recent excludes the concluded context even though it's the most recent"
        );
        assert_eq!(placement.horizon, vec![1], "the concluded context is horizoned instead");
    }

    #[test]
    fn auto_pool_overflow_past_recent_goes_to_the_horizon() {
        // 15 open (non-concluded) contexts: newest 10 -> Recent, the rest out.
        let contexts: Vec<ContextLifecycle<u32>> =
            (1..=15u32).map(|i| auto_ctx(i, i as i64, false)).collect();
        let placement = assign_ring_seats(&contexts);
        let recent = &placement.rings[Band::Recent.index()];
        assert_eq!(recent.len(), RING_SLOTS);
        assert_eq!(recent, &vec![15, 14, 13, 12, 11, 10, 9, 8, 7, 6], "the 10 most recent");
        let mut horizoned = placement.horizon.clone();
        horizoned.sort();
        assert_eq!(horizoned, vec![1, 2, 3, 4, 5], "the five oldest fall past the horizon");
    }

    #[test]
    fn horizon_is_recency_descending_across_demoted_concluded_and_overflow() {
        // Open 1..=12 (activity 10..=120): ids 3..=12 seat in Recent, 1 and 2 overflow.
        let mut contexts: Vec<ContextLifecycle<u32>> =
            (1..=12u32).map(|i| auto_ctx(i, i as i64 * 10, false)).collect();
        contexts.push(ContextLifecycle { last_activity_at: 5, ..demoted_ctx(22, 1) });
        contexts.push(auto_ctx(23, 55, true)); // concluded; ties with 20 on activity
        contexts.push(ContextLifecycle { last_activity_at: 100, ..demoted_ctx(21, 1) });
        contexts.push(auto_ctx(20, 55, true)); // concluded
        let forward = assign_ring_seats(&contexts);
        assert_eq!(
            forward.horizon,
            vec![21, 20, 23, 2, 1, 22],
            "demoted, concluded and overflow interleave by last_activity_at desc, id tiebreak"
        );

        contexts.reverse();
        assert_eq!(assign_ring_seats(&contexts), forward, "input order must not change the placement");
    }

    // ── Ties ─────────────────────────────────────────────────────────────────

    #[test]
    fn ties_break_on_id_ascending() {
        // Same last_activity_at -> lower id wins the earlier (more mouth-ward) seat.
        let contexts = vec![auto_ctx(5, 100, false), auto_ctx(2, 100, false), auto_ctx(9, 100, false)];
        let placement = assign_ring_seats(&contexts);
        assert_eq!(
            placement.rings[Band::Recent.index()],
            vec![2, 5, 9],
            "equal recency ties break on ascending id"
        );
    }

    // ── Combined scenario ────────────────────────────────────────────────────

    #[test]
    fn all_three_rules_compose_without_cross_talk() {
        let contexts = vec![
            promoted_ctx(1, 10),      // Active
            demoted_ctx(2, 10),       // horizon (explicit push-away)
            auto_ctx(3, 500, false),  // Recent
            auto_ctx(4, 500, true),   // concluded, same recency -> horizon
        ];
        let placement = assign_ring_seats(&contexts);
        assert_eq!(placement.rings[Band::Active.index()], vec![1]);
        assert_eq!(placement.rings[Band::Recent.index()], vec![3]);
        let mut horizoned = placement.horizon.clone();
        horizoned.sort();
        assert_eq!(horizoned, vec![2, 4], "demoted and concluded share one destination");
    }

    // ── Property test: conservation ─────────────────────────────────────────

    #[cfg(test)]
    mod props {
        use super::*;
        use proptest::prelude::*;
        use std::collections::HashSet;

        // PROP-SEAT-CONSERVATION: every input context ends up in exactly one
        // place (a ring seat or the horizon) — never duplicated, never
        // dropped, and no ring ever exceeds its RING_SLOTS cap. The most
        // important invariant this refactor could silently break.
        //
        // Cap promotion stamps at RING_SLOTS to respect the debug assertion.
        // Generate pins independently so duplicate and out-of-range digits,
        // concluded contexts and demotions also exercise the fallback paths.
        //
        // Timestamps draw from a deliberately dense 0..10 range so equal
        // stamps actually occur — the id-tiebreak arms of every sort are
        // exercised by the property, not just by the hand-written tie tests.
        proptest! {
            #[test]
            fn prop_every_context_is_seated_or_horizoned_exactly_once(
                promoted in prop::collection::vec(
                    (0..10i64, prop::option::of(0..10i64), prop::option::of(0..12u8)),
                    0..=RING_SLOTS,
                ),
                others in prop::collection::vec(
                    (0..10i64, prop::option::of(0..10i64), prop::option::of(0..10i64), prop::option::of(0..12u8)),
                    0..30,
                ),
            ) {
                let mut contexts: Vec<ContextLifecycle<u32>> = Vec::new();
                let mut next_id = 0u32;
                for (ts, concluded_at, pinned_slot) in promoted {
                    contexts.push(ContextLifecycle { concluded_at, pinned_slot, ..promoted_ctx(next_id, ts) });
                    next_id += 1;
                }
                for (activity, concluded_at, demoted_at, pinned_slot) in others {
                    contexts.push(ContextLifecycle {
                        id: next_id,
                        created_at: 0,
                        concluded_at,
                        last_activity_at: activity,
                        promoted_at: None,
                        pinned_slot,
                        demoted_at,
                    });
                    next_id += 1;
                }

                let placement = assign_ring_seats(&contexts);

                let mut seen: HashSet<u32> = HashSet::new();
                for ring in &placement.rings {
                    prop_assert!(ring.len() <= RING_SLOTS, "a ring exceeded its {} seat cap", RING_SLOTS);
                    for id in ring {
                        prop_assert!(seen.insert(*id), "id {} seated twice", id);
                    }
                }
                let mut assigned = HashSet::new();
                for id in placement.slots.iter().flatten() {
                    prop_assert!(seen.contains(id), "digit targets id {} outside the rings", id);
                    prop_assert!(assigned.insert(*id), "id {} has two digits", id);
                }
                prop_assert_eq!(assigned.len(), seen.len().min(RING_SLOTS));
                for id in &placement.horizon {
                    prop_assert!(seen.insert(*id), "id {} double-counted (horizon + ring, or horizon twice)", id);
                }
                prop_assert_eq!(seen.len(), contexts.len(), "every context must be seated or horizoned exactly once");
            }
        }

        /// The release-mode half of the both-stamps invariant: with
        /// `debug_assert!` compiled out, a pathological both-stamps context
        /// (which the proptest generator's either/or branch can never
        /// produce) must degrade sanely — demoted wins, and seat
        /// conservation holds. Gated to release because in a debug build
        /// (what `cargo test` runs) the same input trips the assert instead
        /// — that half is covered by `both_stamps_set_trips_the_debug_assert`
        /// above. Run with `cargo test --release -p kaijutsu-viz`.
        #[cfg(not(debug_assertions))]
        #[test]
        fn both_stamps_degrades_to_demoted_wins_with_conservation() {
            let mut contexts = vec![
                promoted_ctx(1, 5),
                demoted_ctx(2, 5),
                auto_ctx(3, 5, false),
            ];
            contexts.push(ContextLifecycle {
                id: 4u32,
                created_at: 0,
                concluded_at: None,
                last_activity_at: 0,
                promoted_at: Some(9),
                pinned_slot: None,
                demoted_at: Some(9),
            });

            let placement = assign_ring_seats(&contexts);

            assert!(
                placement.horizon.contains(&4),
                "demoted wins on a both-stamps row — the row goes past the horizon"
            );
            assert!(
                !placement.rings[Band::Active.index()].contains(&4),
                "a both-stamps row must not also take a ring-0 seat"
            );

            let mut seen: HashSet<u32> = HashSet::new();
            for ring in &placement.rings {
                for id in ring {
                    assert!(seen.insert(*id), "id {id} seated twice");
                }
            }
            for id in &placement.horizon {
                assert!(seen.insert(*id), "id {id} double-counted");
            }
            assert_eq!(seen.len(), contexts.len(), "conservation holds despite the corrupt row");
        }
    }
}
