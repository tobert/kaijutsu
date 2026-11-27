//! Document sync — the context change feed → DocumentCache → MainCell.
//!
//! docs/change-feed.md is normative here. The block document is a
//! `ContextMirror` (crates/kaijutsu-client/src/context_feed.rs) fed by a
//! per-context change feed; the old `ServerEvent::BlockTextOps` wire is gone.
//! `handle_block_events` still owns `ContextJoined`; `drain_context_feeds`
//! is the steady-state and recovery driver, replacing the old
//! `check_cache_staleness` poll. The compose draft (Lane C slice 3) rides
//! this same mirror as an ordinary `Status::Draft` block — there is no more
//! separate input-doc hydration or `InputTextOps`/`InputCleared` handling
//! here; see `kaijutsu_client::draft_ledger::draft_of`.

use bevy::prelude::*;

use crate::cell::{
    CellEditor, ConversationScrollState, EditorEntities, FocusTarget, MainCell,
    ViewingConversation,
};
use crate::connection::{RpcResultMessage, ServerEventMessage};
use crate::ui::screen::Screen;
use kaijutsu_client::{RehydrateKind, RehydrateRequest, RehydrateTracker, ServerEvent, follow_target};
use kaijutsu_types::{ContextId, PrincipalId};

/// Which change-feed recoveries are in flight or waiting to retry
/// (`kaijutsu_client::RehydrateTracker`).
#[derive(Resource, Default)]
pub struct RehydrateState(pub RehydrateTracker);

/// The `Screen` a *landed* context switch should reveal, or `None` if the
/// current screen already shows the active context.
///
/// A context's conversation lives on [`Screen::Conversation`]. Any full-viewport
/// screen that hides it — the room (which owns the time well as furniture) and
/// the editor — must yield to Conversation when a context switch lands, so the
/// user actually sees the context they (or the kernel) switched to. This is the
/// *general* fix for the switch-doesn't-drive-Screen gap: it keys on the screen
/// being left, not on which writer requested the switch, so every switch path
/// (peer `switch_context`, server-pushed `ContextSwitched` from fork / `kj
/// context switch`, the dock, …) reveals the context uniformly. The editor-open
/// signal is the mirror of this: it drives `Screen::Editor` from its *own*
/// landing handler, not through here.
fn screen_revealing_switched_context(current: Screen) -> Option<Screen> {
    match current {
        Screen::Conversation => None,
        // Room (well or not) and Editor hide the conversation; reveal it.
        _ => Some(Screen::Conversation),
    }
}

/// Handle context-join bookkeeping (`RpcResultMessage::ContextJoined`).
///
/// The block document itself is no longer hydrated here. A `ContextJoined`
/// carries no document state to apply any more — `drain_context_hydrations`
/// (below) installs the mirror once the background subscribe+`getBlocks`
/// finishes, on its own channel (a live `mpsc::Receiver<FeedEvent>` can't
/// ride `RpcResultMessage`: `MessageReader` hands out shared references, and
/// a receiver can't be moved out of one — see `ContextHydrationChannel`).
/// This function only reacts to the join *event* — set active, satisfy a
/// pending switch. It used to also re-enable scroll-follow whenever the view
/// was near the bottom and layout advanced (streamed block/text changes ride
/// the per-context change feed now; see `drain_context_feeds`) — that was
/// the sticky-follow yank bug: scrolling up within the 50px
/// `is_at_bottom()` band, pausing one frame, and the next streamed block
/// silently snapped the view back to the bottom.
/// Follow is sticky now — once the user scrolls away from the tail it stays
/// off until they explicitly return (`ScrollToEnd`/`start_following`, or
/// scrolling target back to true bottom, `ConversationScrollState::scroll_by`)
/// — so new content arriving is no longer a re-latch trigger. Compose-input
/// hydration is gone too (Lane C slice 3): the draft is an ordinary block,
/// so it arrives on the same change feed as everything else — no separate
/// fetch needed.
pub fn handle_block_events(
    mut result_events: MessageReader<RpcResultMessage>,
    mut doc_cache: ResMut<crate::cell::DocumentCache>,
    mut pending_switch: ResMut<crate::cell::PendingContextSwitch>,
    mut switch_writer: MessageWriter<crate::cell::ContextSwitchRequested>,
) {
    for result in result_events.read() {
        match result {
            RpcResultMessage::ContextJoined { membership } => {
                let ctx_id = membership.context_id;

                if doc_cache.active_id().is_none() {
                    doc_cache.set_active(ctx_id);
                }

                if pending_switch.0 == Some(ctx_id) {
                    info!(
                        "Pending context switch satisfied: {} joined, auto-switching",
                        ctx_id
                    );
                    pending_switch.0 = None;
                    switch_writer.write(crate::cell::ContextSwitchRequested { context_id: ctx_id });
                }
            }
            _ => {}
        }
    }
}

/// Drain the change-feed hydration channel (`ContextHydrationChannel`) and
/// install the results into `DocumentCache`. Separate from `handle_block_events`
/// because a hydration result carries a live `mpsc::Receiver<FeedEvent>`,
/// which cannot travel through the `RpcResultMessage`/Bevy-Message path (see
/// that type's doc comment).
pub fn drain_context_hydrations(
    channel: Res<crate::connection::ContextHydrationChannel>,
    mut doc_cache: ResMut<crate::cell::DocumentCache>,
    mut rehydrates: ResMut<RehydrateState>,
) {
    use crate::connection::ContextHydration;
    for item in channel.drain() {
        match item {
            ContextHydration::Joined {
                context_id,
                expected_epoch,
                mirror,
                feed,
            } => {
                let version = mirror.version();
                if doc_cache.install_for_epoch(
                    context_id,
                    expected_epoch,
                    mirror,
                    Some(feed),
                    || context_id.short(),
                ) {
                    info!("Cache: hydrated {} (version {})", context_id, version);
                } else {
                    debug!(
                        "Cache: rejected obsolete hydration for {} (expected_epoch={:?})",
                        context_id, expected_epoch
                    );
                }
            }
            ContextHydration::Snapshot {
                context_id,
                epoch,
                blocks,
                version,
            } => match doc_cache.apply_snapshot_for_epoch(context_id, epoch, blocks, version) {
                Ok(true) => {
                    rehydrates.0.finished(context_id, epoch);
                    info!("Cache: re-hydrated snapshot for {} (version {})", context_id, version);
                }
                Ok(false) => debug!(
                    "Cache: rejected obsolete snapshot for {} (epoch {}, version {})",
                    context_id, epoch, version
                ),
                Err(e) => {
                    error!("Cache: snapshot apply error for {}: {}", context_id, e);
                    rehydrates.0.failed(context_id, epoch, std::time::Instant::now());
                }
            },
            ContextHydration::RehydrateFailed { context_id, epoch } => {
                rehydrates.0.failed(context_id, epoch, std::time::Instant::now());
            }
            ContextHydration::JoinFailed { context_id } => {
                // The initial subscribe+hydrate failed — start an empty,
                // unfed mirror so the view has something to render.
                // `retry_rehydrates` finds an entry with no feed and
                // subscribes and hydrates it again, with backoff.
                if !doc_cache.contains(context_id) {
                    doc_cache.install(
                        context_id,
                        kaijutsu_client::ContextMirror::new(context_id),
                        None,
                        || context_id.short(),
                    );
                }
            }
        }
    }
}

/// Drain every followed context's change feed once per frame, applying
/// deliveries to their mirrors (`DocumentStore::drain_feeds`) and reacting to
/// `Resubscribed`/`Terminated`/`Desynced` by re-hydrating in the background
/// (docs/change-feed.md rules 21-28). This is the change feed's replacement
/// for the old poll-driven staleness sweep (`check_cache_staleness`, deleted)
/// — recovery is now driven by the feed itself, per context, instead of a
/// coarse generation bump on `ServerEvent::Reconnected`.
pub fn drain_context_feeds(
    mut doc_cache: ResMut<crate::cell::DocumentCache>,
    actor: Option<Res<crate::connection::RpcActor>>,
    hydration_channel: Res<crate::connection::ContextHydrationChannel>,
    mut rehydrates: ResMut<RehydrateState>,
) {
    let signals = doc_cache.drain_feeds();
    let now = std::time::Instant::now();

    for (context_id, signal) in signals {
        let (epoch, kind) = match signal {
            kaijutsu_client::FeedSignal::Updated => continue,
            kaijutsu_client::FeedSignal::Desynced { error: e, epoch } => {
                error!(
                    "context mirror desynced for {}: {} — re-hydrating from a fresh snapshot",
                    context_id, e
                );
                (epoch, RehydrateKind::Snapshot)
            }
            kaijutsu_client::FeedSignal::Resubscribed { epoch } => {
                trace!("context {} resubscribed — re-hydrating from a fresh snapshot", context_id);
                (epoch, RehydrateKind::Snapshot)
            }
            kaijutsu_client::FeedSignal::Terminated { epoch } => {
                warn!("context {} feed terminated — re-subscribing and re-hydrating", context_id);
                (epoch, RehydrateKind::Full)
            }
        };
        match actor.as_ref() {
            Some(actor) => {
                rehydrates.0.begin(context_id, epoch, kind);
                spawn_rehydrate(
                    &actor.handle,
                    RehydrateRequest { context_id, epoch, kind },
                    &hydration_channel,
                );
            }
            // No connection to recover on: the mirror is already buffering,
            // so queue the recovery for `retry_rehydrates`.
            None => rehydrates.0.defer(context_id, epoch, kind, now),
        }
    }
}

/// Start the recoveries the tracker has due: retries whose backoff elapsed,
/// deferred recoveries that had no connection, and entries with no feed that
/// nothing is recovering (a failed first join, or a failed `Terminated`
/// recovery).
pub fn retry_rehydrates(
    doc_cache: Res<crate::cell::DocumentCache>,
    actor: Option<Res<crate::connection::RpcActor>>,
    hydration_channel: Res<crate::connection::ContextHydrationChannel>,
    mut rehydrates: ResMut<RehydrateState>,
) {
    let Some(actor) = actor else {
        return;
    };
    for request in rehydrates.0.poll(&doc_cache.0, std::time::Instant::now()) {
        info!("context {} recovery ({:?}) starting", request.context_id, request.kind);
        spawn_rehydrate(&actor.handle, request, &hydration_channel);
    }
}

/// Run one recovery in the background and report its result on the
/// hydration channel. `Snapshot` keeps the existing feed receiver and only
/// fetches a snapshot; `Full` subscribes from scratch and hydrates a
/// brand-new mirror over the new receiver. A failure is reported as
/// `RehydrateFailed` so `drain_context_hydrations` can schedule the retry.
fn spawn_rehydrate(
    handle: &kaijutsu_client::ActorHandle,
    request: RehydrateRequest,
    hydration_channel: &crate::connection::ContextHydrationChannel,
) {
    let RehydrateRequest { context_id, epoch, kind } = request;
    let handle = handle.clone();
    let tx = hydration_channel.sender();
    bevy::tasks::IoTaskPool::get()
        .spawn(async move {
            let result = match kind {
                RehydrateKind::Snapshot => {
                    handle.fetch_context_snapshot(context_id).await.map(|(blocks, version)| {
                        crate::connection::ContextHydration::Snapshot {
                            context_id,
                            epoch,
                            blocks,
                            version,
                        }
                    }).map_err(|e| e.to_string())
                }
                RehydrateKind::Full => {
                    handle.hydrate_context(context_id).await.map(|(mirror, feed)| {
                        crate::connection::ContextHydration::Joined {
                            context_id,
                            expected_epoch: Some(epoch),
                            mirror,
                            feed,
                        }
                    }).map_err(|e| e.to_string())
                }
            };
            let message = result.unwrap_or_else(|e| {
                log::warn!("{kind:?} recovery failed for {context_id}: {e}");
                crate::connection::ContextHydration::RehydrateFailed { context_id, epoch }
            });
            let _ = tx.send(message);
        })
        .detach();
}

/// Sync the MainCell's content with the active document in DocumentCache.
fn needs_render_sync(
    viewing: Option<&ViewingConversation>,
    context_id: ContextId,
    version: u64,
    principal_id: Option<PrincipalId>,
) -> bool {
    match viewing {
        Some(viewing) => {
            viewing.conversation_id != context_id
                || viewing.last_sync_version != version
                || viewing.principal_id != principal_id
        }
        None => true,
    }
}

pub fn sync_main_cell_to_conversation(
    doc_cache: Res<crate::cell::DocumentCache>,
    entities: Res<EditorEntities>,
    session_principal: Res<crate::cell::SessionPrincipal>,
    scroll_state: Res<ConversationScrollState>,
    focus: Res<FocusTarget>,
    geometries: Query<&crate::view::geometry::ConversationGeometry, With<MainCell>>,
    mut main_cell: Query<(&mut CellEditor, Option<&mut ViewingConversation>), With<MainCell>>,
    mut commands: Commands,
) {
    let Some(active_id) = doc_cache.active_id() else {
        return;
    };
    let Some(entity) = entities.main_cell else {
        return;
    };
    let Some(cached) = doc_cache.get(active_id) else {
        return;
    };

    let ctx_id = cached.mirror.context_id();
    let sync_version = cached.mirror.version();
    let authenticated_principal = session_principal.0;

    let Ok((mut editor, viewing_opt)) = main_cell.get_mut(entity) else {
        return;
    };

    let needs_sync = needs_render_sync(
        viewing_opt.as_deref(),
        ctx_id,
        sync_version,
        authenticated_principal,
    );

    if !needs_sync {
        return;
    }

    // `CellEditor.store` is a `RenderBlockStore` (`view::render_store`) —
    // the local render buffer every other view system already reads
    // (block_border.rs, the view systems, diff_view, timeline, …). The change-feed
    // mirror holds plain `BlockSnapshot`s, so `CellEditor::rebuild_from`
    // materializes them into a fresh store, folded by the viewer's folds for
    // this context, and applies the shared auto-fold rule
    // (`RenderBlockStore::rebuild`). This runs nearly every frame during
    // live streaming, not just at hydration boundaries.
    // `ContextMirror::blocks()` is already document order, so a plain
    // left-to-right insert reproduces it.
    //
    // The local principal's own compose draft (Lane C slice 3: an ordinary
    // `Status::Draft` block riding this same mirror) is skipped here — it
    // already renders in the compose box, so materializing it into the
    // transcript too would double-render it. A co-player's draft is left
    // alone deliberately: watching a neighbor type is a feature, not a bug
    // (see `block_border.rs`'s `Status::Draft` handling).
    let principal_id = session_principal.0.unwrap_or_else(|| editor.store.principal_id());
    // A fold leaves open the block the reader is on.
    let held = focus.reader_block(&scroll_state, geometries.get(entity).ok());
    let rebuilt = editor.rebuild_from(
        ctx_id,
        principal_id,
        cached.mirror.blocks(),
        |block| {
            block.status == kaijutsu_types::Status::Draft
                && session_principal.0.is_some_and(|principal| block.id.principal_id == principal)
        },
        held,
    );
    if let Err(e) = rebuilt {
        tracing::error!("Failed to materialize the render buffer: {e}");
        return;
    }
    editor.store.set_version(sync_version);

    match viewing_opt {
        Some(mut viewing) => {
            viewing.conversation_id = ctx_id;
            viewing.last_sync_version = sync_version;
            viewing.principal_id = authenticated_principal;
        }
        None => {
            commands.entity(entity).insert(ViewingConversation {
                conversation_id: ctx_id,
                last_sync_version: sync_version,
                principal_id: authenticated_principal,
            });
        }
    }

    trace!(
        "Synced MainCell to conversation {} (version {})",
        ctx_id, sync_version
    );
}

/// Handle context switch requests.
pub fn handle_context_switch(
    mut switch_events: MessageReader<crate::cell::ContextSwitchRequested>,
    mut doc_cache: ResMut<crate::cell::DocumentCache>,
    mut scroll_offsets: ResMut<crate::cell::ScrollOffsets>,
    mut scroll_state: ResMut<ConversationScrollState>,
    mut pending_switch: ResMut<crate::cell::PendingContextSwitch>,
    bootstrap: Res<crate::connection::BootstrapChannel>,
    conn_state: Res<crate::connection::RpcConnectionState>,
    screen: Res<State<Screen>>,
    mut next_screen: ResMut<NextState<Screen>>,
) {
    for event in switch_events.read() {
        let ctx_id = event.context_id;

        // A nil ContextId reaching this system means something upstream
        // (kernel, RPC, or subscription layer) leaked a sentinel. Reject
        // it loudly — the cache-miss branch below would otherwise spawn
        // an actor to join nil and produce a useless round-trip failure.
        if ctx_id.is_nil() {
            warn!("handle_context_switch: refusing to switch to nil ContextId");
            continue;
        }

        if !doc_cache.contains(ctx_id) {
            if pending_switch.0 == Some(ctx_id) {
                continue;
            }

            // Cache-miss requires a real KernelId to spawn an actor against.
            // If there's no attached kernel, skip with a warning rather than
            // falling back to KernelId::nil — the spawn would fail downstream
            // anyway and the sentinel would leak into the BootstrapChannel.
            let Some(kernel_id) = conn_state.kernel_id else {
                warn!(
                    "handle_context_switch: cache miss for {} but no kernel attached; skipping",
                    ctx_id
                );
                continue;
            };

            info!(
                "Context switch: cache miss for {}, spawning actor to join",
                ctx_id
            );
            pending_switch.0 = Some(ctx_id);

            let instance = uuid::Uuid::new_v4().to_string();
            let _ = bootstrap
                .tx
                .send(crate::connection::BootstrapCommand::SpawnActor {
                    config: conn_state.ssh_config.clone(),
                    kernel_id: Some(kernel_id),
                    context_id: Some(ctx_id),
                    instance,
                });
            continue;
        }

        if doc_cache.active_id() == Some(ctx_id) {
            continue;
        }

        // Save the outgoing context's scroll position (view state).
        if let Some(active_id) = doc_cache.active_id() {
            scroll_offsets.0.insert(active_id, super::document::SavedScrollPosition {
                offset: scroll_state.offset,
                content_height: scroll_state.content_height,
            });
        }

        doc_cache.set_active(ctx_id);

        // A landed switch is an intent to *view* this context. If a
        // full-viewport screen is hiding the conversation (time well today,
        // editor later), yield to it so the switch is actually visible. Keying
        // on the screen being left — not the switch's source — is what makes
        // this general: every writer that funnels here reveals uniformly.
        if let Some(target) = screen_revealing_switched_context(*screen.get()) {
            info!("Context switch revealing {:?} from {:?}", target, screen.get());
            next_screen.set(target);
        }

        if let Some(position) = scroll_offsets.0.get(&ctx_id) {
            scroll_state.offset = position.offset;
            scroll_state.target_offset = position.offset;
            scroll_state.content_height = position.content_height;
            scroll_state.following = false;
        } else {
            scroll_state.start_following();
        }
    }
}

/// Handle server-pushed context switches (fork, kj context switch).
///
/// Converts `ServerEvent::ContextSwitched` into `ContextSwitchRequested`,
/// which is handled by `handle_context_switch` above.
pub fn handle_server_context_switch(
    mut server_events: MessageReader<ServerEventMessage>,
    mut switch_writer: MessageWriter<crate::cell::ContextSwitchRequested>,
) {
    for ServerEventMessage(event) in server_events.read() {
        if let ServerEvent::ContextSwitched { context_id } = event {
            info!("Server context switch → {}", context_id);
            switch_writer.write(crate::cell::ContextSwitchRequested {
                context_id: *context_id,
            });
        }
    }
}

/// Follow a finished `kj` line from the shell surface (`Ctrl+A r`'s
/// `kj context rotate`, a typed `kj context switch`): switch to the context
/// its data names, but only while the context it ran against is still the
/// one on screen. The hints line says the command that confirms a latch,
/// else the first stdout line. A failed run, or data that cannot be
/// followed, says why.
pub fn follow_kj_results(
    mut results: MessageReader<RpcResultMessage>,
    doc_cache: Res<crate::cell::DocumentCache>,
    mut switch_writer: MessageWriter<crate::cell::ContextSwitchRequested>,
    mut notice: ResMut<crate::ui::ask_sheet::AskNotice>,
    time: Res<Time>,
) {
    let now = time.elapsed_secs_f64();
    for result in results.read() {
        let RpcResultMessage::KjLineFinished { from, result } = result else {
            continue;
        };
        // A latch exits 2; its message is the command that confirms it.
        if let Some(latch) = &result.latch {
            notice.say(format!("to confirm, run: {}", latch.message), now);
            continue;
        }
        if result.exit_code != 0 {
            let why = result.stderr.lines().next().unwrap_or("").trim();
            let text = format!("kj failed (exit {}){}{why}", result.exit_code, if why.is_empty() { "" } else { ": " });
            log::warn!("{text}");
            notice.say(text, now);
            continue;
        }
        let said = result.stdout.lines().next().unwrap_or("done");
        match follow_target(result.data.as_ref(), *from) {
            Ok(Some(target)) if doc_cache.active_id() == Some(*from) => {
                info!("kj: following {} -> {}", from.short(), target.short());
                notice.say(said, now);
                switch_writer.write(crate::cell::ContextSwitchRequested { context_id: target });
            }
            Ok(Some(target)) => {
                notice.say(format!("{said}; {} moved to {}, the view stayed", from.short(), target.short()), now);
            }
            Ok(None) => notice.say(said, now),
            Err(e) => {
                log::warn!("kj result from {} cannot be followed: {e}", from.short());
                notice.say(format!("{said}; cannot follow: {e}"), now);
            }
        }
    }
}

// `check_cache_staleness` (the old poll-driven re-fetch) is gone —
// `drain_context_feeds`, above, replaces it. Each followed context now gets
// its own precise recovery signal straight from its change feed instead of a
// coarse generation bump checked once a frame.

#[cfg(test)]
mod tests {
    use super::*;

    /// The viewer's folds belong to the context: switching to another
    /// context and back keeps a block the viewer reopened open.
    #[test]
    fn a_reopened_fold_survives_a_switch_to_another_context_and_back() {
        use kaijutsu_types::{BlockKind, BlockSnapshotBuilder, Status};

        let principal = PrincipalId::new();
        let block = |ctx, seq, kind| {
            BlockSnapshotBuilder::new(kaijutsu_types::BlockId::new(ctx, principal, seq), kind)
                .status(Status::Done)
                .content("x")
                .build()
        };
        let a = ContextId::new();
        let b = ContextId::new();
        let a_blocks = [block(a, 1, BlockKind::Thinking), block(a, 2, BlockKind::Text)];
        let b_blocks = [block(b, 1, BlockKind::Text)];

        let mut editor = CellEditor::new();
        editor.rebuild_from(a, principal, a_blocks.iter(), |_| false, None).unwrap();
        assert_eq!(editor.toggle_fold(&a_blocks[0].id), Some(false), "reopen it");

        editor.rebuild_from(b, principal, b_blocks.iter(), |_| false, None).unwrap();
        editor.rebuild_from(a, principal, a_blocks.iter(), |_| false, None).unwrap();
        assert!(!editor.block_snapshot(&a_blocks[0].id).unwrap().collapsed);
    }

    #[test]
    fn authenticated_principal_change_rebuilds_the_same_context_version() {
        let context_id = ContextId::new();
        let prior = PrincipalId::new();
        let next = PrincipalId::new();
        let viewing = ViewingConversation {
            conversation_id: context_id,
            last_sync_version: 7,
            principal_id: Some(prior),
        };

        assert!(needs_render_sync(Some(&viewing), context_id, 7, Some(next)));
        assert!(!needs_render_sync(Some(&viewing), context_id, 7, Some(prior)));
    }

    /// Already on Conversation → no transition (don't churn the FSM on every
    /// in-conversation switch, e.g. dock clicks).
    #[test]
    fn switching_while_on_conversation_does_not_transition() {
        assert_eq!(
            screen_revealing_switched_context(Screen::Conversation),
            None
        );
    }

    /// The bug this fixes: a switch landing while the room (which owns the
    /// time well as furniture, zoomed in or not — `Screen::TimeWell` retired
    /// in Slice D, `lovely-swimming-prism.md`) owns the viewport must reveal
    /// the conversation, not leave the user staring at the room. Covers both
    /// the peer `switch_context` action and the server-pushed
    /// `ContextSwitched` (fork / `kj context switch`) — both funnel through
    /// `handle_context_switch`, which is where this decision is applied.
    #[test]
    fn switching_while_in_room_reveals_conversation() {
        assert_eq!(
            screen_revealing_switched_context(Screen::Room),
            Some(Screen::Conversation)
        );
    }

    #[test]
    fn context_switch_opens_at_the_tail_unless_a_reading_position_was_saved() {
        use crate::cell::{ContextSwitchRequested, DocumentCache, EditorEntities, PendingContextSwitch, ScrollOffsets};
        use crate::connection::{BootstrapChannel, RpcConnectionState};

        let mut app = App::new();
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let (_, rx) = tokio::sync::mpsc::unbounded_channel();
        app.add_message::<ContextSwitchRequested>()
            .init_resource::<DocumentCache>()
            .init_resource::<ScrollOffsets>()
            .init_resource::<PendingContextSwitch>()
            .init_resource::<RpcConnectionState>()
            .insert_resource(BootstrapChannel { tx, rx: std::sync::Mutex::new(rx) })
            .insert_resource(State::new(Screen::Conversation))
            .init_resource::<NextState<Screen>>()
            .init_resource::<Time>()
            .init_resource::<crate::input::ScrollConfig>()
            .init_resource::<EditorEntities>()
            .insert_resource(ConversationScrollState {
                following: false,
                content_height: 1800.0,
                visible_height: 400.0,
                pending_scroll_anchor: Some(23.0),
                ..Default::default()
            })
            .add_systems(Update, (handle_context_switch, crate::view::scroll::smooth_scroll).chain());

        let (read_from_top, unread) = (ContextId::new(), ContextId::new());
        {
            let mut docs = app.world_mut().resource_mut::<DocumentCache>();
            for id in [read_from_top, unread] {
                docs.install(id, kaijutsu_client::ContextMirror::new(id), None, || id.short());
            }
            docs.set_active(read_from_top);
        }
        app.world_mut().write_message(ContextSwitchRequested { context_id: unread });
        app.update();
        let scroll = app.world().resource::<ConversationScrollState>();
        assert_eq!(scroll.offset, 1400.0, "the unknown position opens at the bottom");

        app.world_mut().resource_mut::<ConversationScrollState>().content_height = 2200.0;
        app.update();
        assert_eq!(app.world().resource::<ConversationScrollState>().offset, 1800.0,
            "follow the tail as the incoming transcript is measured");

        app.world_mut().write_message(ContextSwitchRequested { context_id: read_from_top });
        app.update();
        let scroll = app.world().resource::<ConversationScrollState>();
        assert_eq!(scroll.offset, 0.0, "the top is a valid saved position");
        assert!(!scroll.following);

        app.world_mut().resource_mut::<ConversationScrollState>().content_height = 500.0;
        app.world_mut().write_message(ContextSwitchRequested { context_id: unread });
        app.update();
        let scroll = app.world().resource::<ConversationScrollState>();
        assert_eq!(scroll.target_offset, 1800.0,
            "the shorter outgoing transcript must not clamp the saved position");
    }

    fn rotate_data(from: ContextId, successor: ContextId) -> serde_json::Value {
        serde_json::json!({"context_id": successor.to_hex(), "rotated_from": from.to_hex()})
    }

    fn kj_app(active: ContextId) -> App {
        let mut app = App::new();
        app.add_message::<RpcResultMessage>()
            .add_message::<crate::cell::ContextSwitchRequested>()
            .init_resource::<crate::ui::ask_sheet::AskNotice>()
            .init_resource::<Time>()
            .init_resource::<crate::cell::DocumentCache>()
            .add_systems(Update, follow_kj_results);
        app.world_mut()
            .resource_mut::<crate::cell::DocumentCache>()
            .set_active(active);
        app
    }

    fn finished(from: ContextId, exit_code: i32, stderr: &str, data: Option<serde_json::Value>) -> RpcResultMessage {
        RpcResultMessage::KjLineFinished {
            from,
            result: kaijutsu_client::rpc::KjExecutionResult {
                exit_code,
                stdout: String::new(),
                stderr: stderr.into(),
                command_block_id: None,
                latch: None,
                data,
            },
        }
    }

    fn switches(app: &mut App) -> Vec<ContextId> {
        let msgs = app.world().resource::<Messages<crate::cell::ContextSwitchRequested>>();
        msgs.iter_current_update_messages().map(|m| m.context_id).collect()
    }

    #[test]
    fn a_rotation_of_the_seat_on_screen_switches_to_the_successor() {
        let (from, next) = (ContextId::new(), ContextId::new());
        let mut app = kj_app(from);
        app.world_mut().write_message(finished(from, 0, "", Some(rotate_data(from, next))));
        app.update();
        assert_eq!(switches(&mut app), vec![next]);
    }

    #[test]
    fn a_rotation_of_a_seat_no_longer_on_screen_does_not_move_the_view() {
        let (from, next, here) = (ContextId::new(), ContextId::new(), ContextId::new());
        let mut app = kj_app(here);
        app.world_mut().write_message(finished(from, 0, "", Some(rotate_data(from, next))));
        app.update();
        assert!(switches(&mut app).is_empty());
    }

    fn notice(app: &App) -> Option<String> {
        app.world().resource::<crate::ui::ask_sheet::AskNotice>().current(0.0).map(str::to_string)
    }

    /// The first stdout line, or a latch's confirming command. A latch exits
    /// 2, so it is read before the exit code.
    #[test]
    fn a_finished_line_says_its_first_stdout_line_or_its_latch() {
        let here = ContextId::new();
        let mut app = kj_app(here);
        let mut said = finished(here, 0, "", None);
        if let RpcResultMessage::KjLineFinished { result, .. } = &mut said {
            result.stdout = "renamed to banto\nmore".into();
        }
        app.world_mut().write_message(said);
        app.update();
        assert_eq!(notice(&app).as_deref(), Some("renamed to banto"));
        let mut latched = finished(here, 2, "kj context archive: confirmation required\n", None);
        if let RpcResultMessage::KjLineFinished { result, .. } = &mut latched {
            result.latch = Some(kaijutsu_client::rpc::KjLatch {
                command: "kj context archive".into(),
                target: "x".into(),
                message: "kj context archive x --confirm".into(),
            });
        }
        app.world_mut().write_message(latched);
        app.update();
        assert_eq!(notice(&app).as_deref(), Some("to confirm, run: kj context archive x --confirm"));
    }

    #[test]
    fn a_failed_rotation_says_why_and_stays() {
        let from = ContextId::new();
        let mut app = kj_app(from);
        app.world_mut()
            .write_message(finished(from, 1, "kj context rotate: lacks the 'operator' capability\n", None));
        app.update();
        assert!(switches(&mut app).is_empty());
        let notice = app.world().resource::<crate::ui::ask_sheet::AskNotice>();
        assert_eq!(
            notice.current(0.0),
            Some("kj failed (exit 1): kj context rotate: lacks the 'operator' capability")
        );
    }
}
