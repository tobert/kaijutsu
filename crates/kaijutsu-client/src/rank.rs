//! Shared roster placement for the desktop well, terminal and session pickers.
//! Digit order can be sparse. A rank index is not a keyboard shortcut.

use kaijutsu_types::ContextId;
use kaijutsu_viz::layout::{ALL_BANDS, Band, ContextLifecycle, WellPlacement, assign_ring_seats};

use crate::rpc::ContextInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RankedSeat {
    pub context_id: ContextId,
    pub band: Band,
    /// `None` for Recent rows still available to browse after all digits fill.
    pub digit: Option<usize>,
}

/// Map a kernel listing to roster digits, browsing bands and the horizon.
pub fn assign_placement(contexts: &[ContextInfo]) -> WellPlacement<ContextId> {
    let lifecycles: Vec<_> = contexts.iter().filter(|c| !c.archived)
        .map(|c| ContextLifecycle {
            id: c.id,
            created_at: c.created_at as i64,
            concluded_at: c.concluded_at.map(|t| t as i64),
            last_activity_at: c.last_activity_at.unwrap_or(c.created_at) as i64,
            promoted_at: c.promoted_at.map(|t| t as i64),
            pinned_slot: c.pinned_slot,
            demoted_at: c.demoted_at.map(|t| t as i64),
        })
        .collect();
    assign_ring_seats(&lifecycles)
}

/// Occupied digits in order, followed by the remaining Recent rows in recency order.
pub fn ranked_seats(contexts: &[ContextInfo]) -> Vec<RankedSeat> {
    let placement = assign_placement(contexts);
    let mut seats = Vec::new();
    for band in ALL_BANDS {
        for &context_id in &placement.rings[band.index()] {
            seats.push(RankedSeat { context_id, band, digit: placement.digit(&context_id) });
        }
    }
    seats.sort_by_key(|seat| seat.digit.unwrap_or(usize::MAX));
    seats
}

/// Just the ranked ids, in the same order [`ranked_seats`] returns them —
/// for a caller that doesn't need to distinguish bands.
pub fn ranked_context_ids(contexts: &[ContextInfo]) -> Vec<ContextId> {
    ranked_seats(contexts).into_iter().map(|s| s.context_id).collect()
}

/// Which context a start with no `--context` opens: the last one this client
/// viewed if it is still live, else the console, else the only live root
/// console. `None` leaves the choice to the ranked seats. The wire facts
/// decide, never a label.
pub fn start_candidate(saved: Option<ContextId>, contexts: &[ContextInfo]) -> Option<ContextId> {
    let live = |c: &&ContextInfo| c.concluded_at.is_none() && !c.archived;
    if let Some(id) = saved
        && contexts.iter().filter(live).any(|c| c.id == id)
    {
        return Some(id);
    }
    // The console, the context a person's sheet points at, is where the
    // person works. Without one, a single live root console is unambiguous;
    // several are not, so no candidate.
    if let Some(console) = contexts.iter().filter(live).find(|c| c.is_console) {
        return Some(console.id);
    }
    let roots: Vec<&ContextInfo> = contexts.iter().filter(live).filter(|c| c.is_root_console).collect();
    match roots.as_slice() {
        [only] => Some(only.id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(label: &str) -> ContextInfo {
        ContextInfo {
            id: ContextId::new(),
            label: label.to_string(),
            forked_from: None,
            provider: String::new(),
            model: String::new(),
            created_at: 1_000,
            trace_id: [0u8; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: kaijutsu_types::Status::Pending,
            last_activity_at: None,
            track_id: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            context_window: None,
            context_used_tokens: None,
            context_used_pct: None,
            background_running_count: 0,
            background_oldest_running_started_at: None,
            background_last_finished_at: None,
            background_last_finished_status: None,
            background_last_exit_code: None,
            origin_host: None,
            cwd: None,
            last_call_at: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_ttl_secs: None,
            input_tokens: None,
            cost: None,
            side_costs: Vec::new(),
            performer: None,
            performed_by_person: false,
            is_root_console: false,
            is_console: false,
            is_mcp_session: false,
            hud: Default::default(),
        }
    }

    #[test]
    fn sparse_pins_leave_lower_digits_for_recent_contexts() {
        let mut high = ctx("high");
        high.promoted_at = Some(1);
        high.pinned_slot = Some(7);
        let mut low = ctx("low");
        low.promoted_at = Some(2);
        low.pinned_slot = Some(0);
        let recent = ctx("recent");
        let expected = [low.id, recent.id, high.id];
        let contexts = [high, low, recent];
        assert_eq!(ranked_context_ids(&contexts), expected);
        let seats = ranked_seats(&contexts);
        assert_eq!(seats.iter().map(|s| s.digit).collect::<Vec<_>>(), [Some(0), Some(1), Some(7)]);
        assert_eq!(seats[1].band, Band::Recent);
        assert_eq!(seats[2].band, Band::Active);
    }

    #[test]
    fn ring0_comes_first_in_promote_order() {
        let mut a = ctx("second-promoted");
        a.promoted_at = Some(2_000);
        let mut b = ctx("first-promoted");
        b.promoted_at = Some(1_000);
        let c = ctx("never-promoted");

        let ranked = ranked_context_ids(&[a.clone(), b.clone(), c.clone()]);
        assert_eq!(ranked[0], b.id, "earlier promote takes the earlier seat");
        assert_eq!(ranked[1], a.id);
        assert_eq!(ranked[2], c.id, "the auto pool follows ring 0");
    }

    #[test]
    fn ring1_falls_back_to_recency() {
        let mut older = ctx("older");
        older.last_activity_at = Some(5_000);
        let mut newer = ctx("newer");
        newer.last_activity_at = Some(9_000);
        let ranked = ranked_context_ids(&[older.clone(), newer.clone()]);
        assert_eq!(ranked, vec![newer.id, older.id]);
    }

    #[test]
    fn demoted_contexts_leave_the_picker() {
        let mut gone = ctx("demoted");
        gone.demoted_at = Some(7_000);
        let kept = ctx("kept");
        let ranked = ranked_context_ids(&[gone.clone(), kept.clone()]);
        assert_eq!(ranked, vec![kept.id]);
    }

    #[test]
    fn archived_contexts_are_not_offered_as_sessions() {
        let mut arch = ctx("archived");
        arch.archived = true;
        arch.promoted_at = Some(1); // even a promoted one
        let live = ctx("live");
        let ranked = ranked_context_ids(&[arch, live.clone()]);
        assert_eq!(ranked, vec![live.id]);
    }

    #[test]
    fn concluded_contexts_drop_past_the_horizon() {
        let mut done = ctx("concluded");
        done.concluded_at = Some(8_000);
        let open = ctx("open");
        let ranked = ranked_context_ids(&[done, open.clone()]);
        assert_eq!(ranked, vec![open.id]);
    }

    /// `ranked_seats` is the richer API `ranked_context_ids` is built on —
    /// new with this move, so it earns its own direct test rather than only
    /// being exercised indirectly through the flat helper.
    #[test]
    fn ranked_seats_tags_each_id_with_its_band() {
        let mut promoted = ctx("promoted");
        promoted.promoted_at = Some(1_000);
        let auto = ctx("auto-pool");

        let seats = ranked_seats(&[promoted.clone(), auto.clone()]);
        assert_eq!(seats.len(), 2);
        assert_eq!(seats[0], RankedSeat { context_id: promoted.id, band: Band::Active, digit: Some(0) });
        assert_eq!(seats[1], RankedSeat { context_id: auto.id, band: Band::Recent, digit: Some(1) });
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use kaijutsu_types::Status;

    /// A context a model character performs.
    fn ctx(label: &str) -> ContextInfo {
        test_context_info(label)
    }

    /// A person's root console: the wire facts, whatever its label.
    fn root(label: &str) -> ContextInfo {
        let mut info = test_context_info(label);
        info.is_root_console = true;
        info.performed_by_person = true;
        info
    }

    /// The console a person's sheet points at.
    fn console(label: &str) -> ContextInfo {
        let mut info = test_context_info(label);
        info.is_console = true;
        info
    }

    fn test_context_info(label: &str) -> ContextInfo {
        ContextInfo {
            id: ContextId::new(),
            label: label.to_string(),
            forked_from: None,
            provider: String::new(),
            model: String::new(),
            created_at: 1_000,
            trace_id: [0u8; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: Status::Pending,
            last_activity_at: None,
            track_id: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            context_window: None,
            context_used_tokens: None,
            context_used_pct: None,
            background_running_count: 0,
            background_oldest_running_started_at: None,
            background_last_finished_at: None,
            background_last_finished_status: None,
            background_last_exit_code: None,
            origin_host: None,
            cwd: None,
            last_call_at: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_ttl_secs: None,
            input_tokens: None,
            cost: None,
            side_costs: Vec::new(),
            performer: None,
            performed_by_person: false,
            is_root_console: false,
            is_console: false,
            is_mcp_session: false,
            hud: Default::default(),
        }
    }

    #[test]
    fn a_live_saved_context_wins_over_the_root() {
        let root = root("amy");
        let kaijutsu = ctx("kaijutsu");
        let saved = kaijutsu.id;
        let contexts = vec![root, kaijutsu];
        assert_eq!(start_candidate(Some(saved), &contexts), Some(saved));
    }

    #[test]
    fn a_saved_context_that_is_archived_or_gone_falls_back_to_the_root() {
        let root = root("amy");
        let root_id = root.id;
        let mut archived = ctx("old");
        archived.archived = true;
        let archived_id = archived.id;
        let contexts = vec![root, archived];
        assert_eq!(start_candidate(Some(archived_id), &contexts), Some(root_id));
        assert_eq!(start_candidate(Some(ContextId::new()), &contexts), Some(root_id));
    }

    /// The label decides nothing: a context labeled `console` that the
    /// sheet does not point at is not the console, and a root console
    /// labeled `console` is a root console.
    #[test]
    fn a_context_labeled_console_does_not_win_by_its_label() {
        let contexts = vec![root("banto"), root("console")];
        assert_eq!(start_candidate(None, &contexts), None);
        let human = root("amy");
        let human_id = human.id;
        assert_eq!(start_candidate(None, &[human, ctx("console")]), Some(human_id));
    }

    #[test]
    fn the_console_is_the_start_candidate_over_the_human_root() {
        let human = root("amy");
        let console = console("banto");
        let console_id = console.id;
        assert_eq!(start_candidate(None, &[human, console]), Some(console_id));
    }

    #[test]
    fn with_several_roots_and_no_console_there_is_no_candidate() {
        let contexts = vec![root("amy"), root("bob")];
        assert_eq!(start_candidate(None, &contexts), None);
    }

    /// A person's other context (a `Ctrl+Z` child) is not a root console.
    #[test]
    fn a_single_root_is_the_candidate_when_there_is_nothing_saved() {
        let root = root("amy");
        let root_id = root.id;
        let mut person_child = ctx("amy-shell");
        person_child.performed_by_person = true;
        let contexts = vec![ctx("kaijutsu"), person_child, root];
        assert_eq!(start_candidate(None, &contexts), Some(root_id));
    }
}
