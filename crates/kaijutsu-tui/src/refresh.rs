//! Background refresh for the rank and tracks via spawned [`fetch`] tasks
//! whose [`Refreshed`] answers land through `select!` without blocking input.
//! Single-flight; open asks arrive via the actor's ledger watch instead.

use kaijutsu_client::{ContextInfo, TrackInfo, turn_liveness::ListingStart};
use kaijutsu_types::ContextId;

use crate::app::App;
use crate::bridge::KernelBridge;
use crate::picker;

/// One finished round. A `None` is a call that failed: the app keeps what
/// it had, the way the loop always has.
#[derive(Default)]
pub struct Refreshed {
    pub started: ListingStart,
    pub contexts: Option<Vec<ContextInfo>>,
    pub own_root_console_id: Option<ContextId>,
    pub tracks: Option<Vec<TrackInfo>>,
    /// A failed `list_contexts` round. The rank and the hot set it drives
    /// keep whatever they had — `contexts` is `None` alongside this, so
    /// [`apply`] never overwrites a good listing with nothing — but the
    /// player needs telling why the picker stopped moving.
    pub context_error: Option<String>,
    /// [`App::listing_epoch`] when the round started. A listing the app
    /// replaced since then is newer than this round's, which [`apply`]
    /// leaves alone.
    pub epoch: u64,
}

/// Run one round against the kernel. Every await in the refresh lives here.
pub async fn fetch(bridge: KernelBridge, epoch: u64) -> Refreshed {
    let started = ListingStart::default();
    let (contexts, own_root_console_id, context_error) = match bridge.list_contexts_with_root().await {
        Ok((contexts, own_root_console_id)) => (Some(contexts), own_root_console_id, None),
        Err(error) => (None, None, Some(format!("cannot refresh the context rank: {error}"))),
    };
    let tracks = bridge.actor().list_tracks().await.ok();
    Refreshed { started, contexts, own_root_console_id, tracks, context_error, epoch }
}

/// Fold a finished round into the app. No await: this runs on the loop.
pub fn apply(app: &mut App, refreshed: Refreshed) {
    // Remember the current context's live label before replacing the listing so
    // we can detect a rotation (the current context became archived and a live
    // successor now carries its label) and prime `:kj context switch <id>`.
    let prev_live_label = app.current.and_then(|cur| {
        app.contexts
            .iter()
            .find(|c| c.id == cur && !c.archived && !c.label.is_empty())
            .map(|c| (cur, c.label.clone()))
    });

    // A listing replaced or invalidated while this round ran is newer
    // than the round's; the next round picks it up.
    if refreshed.epoch == app.listing_epoch() {
        if let Some(mut contexts) = refreshed.contexts
            && app.turns.reconcile(refreshed.started, &mut contexts)
        {
            app.set_context_listing(contexts, refreshed.own_root_console_id);
            if let Some((cur, label)) = prev_live_label {
                maybe_prime_rotation_switch(app, cur, &label);
            }
        } else if let Some(error) = refreshed.context_error {
            app.invalidate_own_root_console();
            app.note(error);
        }
    }
    if let Some(tracks) = refreshed.tracks {
        app.tracks = tracks.iter().map(picker::track_row_from).collect();
        app.track_infos = tracks;
    }
    app.refresh_picker(kaijutsu_types::now_millis());
}

/// If `cur` was just archived and a live successor took over its `label`,
/// prime `:kj context switch <successor_hex>` once so one `Enter` follows it.
fn maybe_prime_rotation_switch(app: &mut App, cur: kaijutsu_types::ContextId, label: &str) {
    if app.current != Some(cur) || app.rotation_primed.contains(&cur) {
        return;
    }
    let cur_still_live = app.contexts.iter().any(|c| c.id == cur && !c.archived);
    if cur_still_live {
        return;
    }
    let Some(successor) = app
        .contexts
        .iter()
        .find(|c| c.id != cur && !c.archived && c.label == label)
        .cloned()
    else {
        return;
    };
    app.rotation_primed.insert(cur);
    let can_prime = !app.screen.is_full_screen()
        && app.overlay.picker().is_none()
        && app.overlay.boards().is_none()
        && app.overlay.stage().is_none()
        && app.compose.command_line().is_none()
        && app.compose.text().is_empty();
    if can_prime {
        let _ = app
            .compose
            .open_command(&format!("kj context switch {}", successor.id.to_hex()));
        app.note(format!(
            "{label} rotated — press Enter to switch to {}",
            successor.id.short()
        ));
    } else {
        app.note(format!(
            "{label} rotated — successor is {}",
            successor.id.to_hex()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::ContextId;

    /// A minimal `ContextInfo` row, named so a test can tell which one
    /// survived a fold.
    fn context_row(label: &str) -> ContextInfo {
        ContextInfo {
            id: ContextId::new(),
            label: label.to_string(),
            forked_from: None,
            provider: String::new(),
            model: "deepseek/deepseek-v4".to_string(),
            created_at: 1_000,
            trace_id: [0u8; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: kaijutsu_types::Status::Pending,
            last_activity_at: Some(1_000),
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
    fn turn_liveness_completion_during_refresh_does_not_reappear() {
        let mut app = App::new("player");
        let mut busy = context_row("busy");
        busy.hud.turn_in_flight = true;
        app.set_contexts(vec![busy.clone()]);
        let mut updated = busy.clone();
        updated.label = "renamed".into();
        let stale = Refreshed { epoch: app.listing_epoch(), contexts: Some(vec![updated]), ..Default::default() };
        assert!(app.mark_turn_ended(busy.id));
        apply(&mut app, stale);
        assert_eq!(app.contexts[0].label, "renamed");
        assert!(!app.contexts[0].hud.turn_in_flight);
        let fresh = Refreshed { epoch: app.listing_epoch(), contexts: Some(vec![busy]), ..Default::default() };
        apply(&mut app, fresh);
        assert!(app.contexts[0].hud.turn_in_flight);
        assert!(!app.any_turn_running(), "a listing alone should not prevent quitting");
    }

    /// A round whose listing predates a newer local listing (e.g. `Ctrl+Z` create)
    /// leaves the newer listing intact; newer rounds apply.
    #[test]
    fn a_round_older_than_the_local_listing_does_not_overwrite_it() {
        let mut app = App::new("ann");
        let root = context_row("ann");
        app.set_contexts(vec![root.clone()]);
        let round_started = app.listing_epoch();
        let shell = context_row("ann-shell");
        app.set_contexts(vec![root.clone(), shell.clone()]);
        apply(&mut app, Refreshed { contexts: Some(vec![root.clone()]), epoch: round_started, ..Default::default() });
        assert_eq!(app.contexts, vec![root.clone(), shell.clone()], "a stale round kept the newer listing");

        let fresh = app.listing_epoch();
        apply(&mut app, Refreshed { contexts: Some(vec![root.clone()]), epoch: fresh, ..Default::default() });
        assert_eq!(app.contexts, vec![root], "a round read after the local listing applies");
    }

    #[test]
    fn own_root_changes_only_with_the_accepted_listing() {
        let mut app = App::new("person");
        let mut predecessor = context_row("console");
        predecessor.is_root_console = true;
        let mut successor = context_row("console");
        successor.is_root_console = true;
        app.set_context_listing(vec![predecessor.clone()], Some(predecessor.id));
        let earlier = app.listing_epoch();
        apply(&mut app, Refreshed {
            contexts: Some(vec![successor.clone()]),
            own_root_console_id: Some(successor.id),
            epoch: earlier,
            ..Default::default()
        });
        assert_eq!(app.own_root_console_id, Some(successor.id));
        apply(&mut app, Refreshed {
            contexts: Some(vec![predecessor.clone()]),
            own_root_console_id: Some(predecessor.id),
            epoch: earlier,
            ..Default::default()
        });
        assert_eq!(app.own_root_console_id, Some(successor.id));
        let epoch = app.listing_epoch();
        apply(&mut app, Refreshed { contexts: Some(vec![successor]), epoch, ..Default::default() });
        assert_eq!(app.own_root_console_id, None, "an absent field clears the hint, even with a root row");
    }

    /// A failed `list_contexts` round is a `None` alongside a
    /// `context_error`, never an empty listing: the rank and the hot set it
    /// drives keep the last good row, and the player is told why the picker
    /// stopped moving.
    #[test]
    fn a_failed_context_round_keeps_the_old_rank_and_says_why() {
        let mut app = App::new("ann");
        let mut kept = context_row("kept");
        kept.is_root_console = true;
        app.set_context_listing(vec![kept.clone()], Some(kept.id));
        let epoch = app.listing_epoch();
        apply(
            &mut app,
            Refreshed {
                context_error: Some("cannot refresh the context rank: kernel unreachable".into()),
                epoch,
                ..Default::default()
            },
        );
        assert_eq!(app.contexts, vec![kept], "a failed round never blanks the rank");
        assert_eq!(app.own_root_console_id, None, "a failed round clears the routing hint");
        assert_eq!(app.notice(), Some("cannot refresh the context rank: kernel unreachable"));
    }

    /// When the current context rotates (becomes archived while a live
    /// successor takes its label), the command bar is primed once with
    /// `:kj context switch <successor_hex>` so one Enter jumps to it, and
    /// dismissing the bar does not re-prime on later refreshes.
    #[test]
    fn rotating_current_context_primes_switch_command_once() {
        let mut app = App::new("ann");
        let old = context_row("banto");
        app.set_contexts(vec![old.clone()]);
        app.current = Some(old.id);

        let mut archived_old = old.clone();
        archived_old.archived = true;
        archived_old.label.clear();
        let successor = context_row("banto");

        let epoch = app.listing_epoch();
        apply(
            &mut app,
            Refreshed {
                contexts: Some(vec![archived_old.clone(), successor.clone()]),
                epoch,
                ..Default::default()
            },
        );
        assert_eq!(
            app.compose.command_line().as_deref(),
            Some(format!(":kj context switch {}", successor.id.to_hex()).as_str())
        );

        // User hits Esc to stay and read the archived transcript; a later
        // refresh must not re-open the command bar.
        app.compose.press(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.compose.command_line(), None);
        let epoch2 = app.listing_epoch();
        apply(
            &mut app,
            Refreshed {
                contexts: Some(vec![archived_old, successor]),
                epoch: epoch2,
                ..Default::default()
            },
        );
        assert_eq!(app.compose.command_line(), None);
    }
}
