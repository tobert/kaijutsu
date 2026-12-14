//! Drift state management and polling.
//!
//! Provides the `DriftState` resource that powers drift-aware widgets.
//! Periodically polls the server for context list and staged drift queue
//! via ActorHandle.

use bevy::prelude::*;

use kaijutsu_client::{ContextInfo, StagedDriftInfo, turn_liveness::{ListingStart, TurnLiveness}};
use kaijutsu_types::BlockKind;
use kaijutsu_types::ContextId;

use crate::connection::{RpcActor, RpcResultChannel, RpcResultMessage, ServerEventMessage};

/// How often to poll drift state (seconds).
const DRIFT_POLL_INTERVAL: f64 = 5.0;

/// How long a drift notification stays visible (seconds).
const NOTIFICATION_DURATION: f64 = 5.0;

// ============================================================================
// Resource
// ============================================================================

/// Drift state resource — populated by polling, consumed by widgets and constellation.
#[derive(Resource, Default)]
pub struct DriftState {
    pub turns: TurnLiveness,
    /// All contexts registered in the drift router.
    pub contexts: Vec<ContextInfo>,
    /// Staged (pending) drift operations.
    pub staged: Vec<StagedDriftInfo>,
    /// Our own context ID (for determining push direction).
    pub local_context_id: Option<ContextId>,
    /// Last poll timestamp (from `Time::elapsed_secs_f64()`).
    pub last_poll: Option<f64>,
    /// Whether we've received at least one successful poll.
    pub loaded: bool,
    /// Transient notification for incoming drift (auto-dismisses).
    pub notification: Option<DriftNotification>,
}

impl DriftState {
    pub(super) fn forget_turns(&mut self) {
        self.turns.forget(&mut self.contexts);
        self.last_poll = None;
    }

    fn poll_due(&self, elapsed: f64) -> bool {
        match self.last_poll {
            Some(last) => elapsed - last >= DRIFT_POLL_INTERVAL,
            None => self.local_context_id.is_some() || elapsed >= DRIFT_POLL_INTERVAL,
        }
    }

    /// Count of staged drifts.
    pub fn staged_count(&self) -> usize {
        self.staged.len()
    }
}

/// Transient notification for drift arrival.
#[derive(Debug, Clone)]
pub struct DriftNotification {
    /// Source context short ID.
    pub source_ctx: String,
    /// Preview of content (first ~40 chars).
    pub preview: String,
    /// When the notification was created.
    pub created_at: f64,
}

// ============================================================================
// Plugin
// ============================================================================

/// Plugin for drift state management.
pub struct DriftPlugin;

impl Plugin for DriftPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<DriftState>().add_systems(
            Update,
            (
                poll_drift_state,
                update_drift_state,
                detect_drift_arrival,
                dismiss_stale_notifications,
            )
                .chain(),
        );
    }
}

// ============================================================================
// Systems
// ============================================================================

/// Poll drift state from server at regular intervals.
///
/// Follows the `poll_server_events` pattern: clone handle, spawn async,
/// send results via `RpcResultChannel`.
fn poll_drift_state(
    actor: Option<Res<RpcActor>>,
    mut drift_state: ResMut<DriftState>,
    time: Res<Time>,
    result_channel: Res<RpcResultChannel>,
) {
    let Some(actor) = actor else { return };

    let elapsed = time.elapsed_secs_f64();

    // Throttle: only poll every DRIFT_POLL_INTERVAL seconds
    if !drift_state.poll_due(elapsed) {
        return;
    }

    // Set last_poll immediately to prevent stacking concurrent requests
    drift_state.last_poll = Some(elapsed);

    // Spawn async task to fetch both context list and drift queue
    let handle = actor.handle.clone();
    let tx = result_channel.sender();

    bevy::tasks::IoTaskPool::get()
        .spawn(async move {
            let started = ListingStart::default();
            match handle.list_contexts().await {
                Ok(contexts) => {
                    let _ = tx.send(RpcResultMessage::DriftContextsReceived { started, contexts });
                }
                Err(e) => {
                    log::debug!("drift poll: list_all_contexts failed: {e}");
                }
            }

            // Fetch staged queue
            match handle.drift_queue().await {
                Ok(staged) => {
                    let _ = tx.send(RpcResultMessage::DriftQueueReceived { staged });
                }
                Err(e) => {
                    log::debug!("drift poll: drift_queue failed: {e}");
                }
            }
        })
        .detach();
}

/// Drain `DriftContextsReceived`, `DriftQueueReceived`, and `ContextJoined` into `DriftState`.
///
/// All RPC result processing lives here to avoid multiple `MessageReader<RpcResultMessage>`
/// systems independently consuming the same event stream.
fn update_drift_state(
    mut drift_state: ResMut<DriftState>,
    mut events: MessageReader<RpcResultMessage>,
    mut server_events: MessageReader<ServerEventMessage>,
) {
    for event in events.read() {
        match event {
            RpcResultMessage::DriftContextsReceived { started, contexts } => {
                let mut contexts = contexts.clone();
                if !drift_state.turns.reconcile(*started, &mut contexts) {
                    continue;
                }
                if !drift_state.loaded {
                    log::info!("DriftState: initial load, {} contexts", contexts.len());
                } else {
                    log::debug!("DriftState: poll, {} contexts", contexts.len());
                }
                drift_state.contexts = contexts;
                drift_state.loaded = true;
            }
            RpcResultMessage::DriftQueueReceived { staged } => {
                drift_state.staged = staged.clone();
            }
            RpcResultMessage::ContextJoined { membership, .. } => {
                drift_state.local_context_id = Some(membership.context_id);
                // A direct attach hydrates the document without listing contexts.
                if !drift_state.contexts.iter().any(|ctx| ctx.id == membership.context_id) {
                    drift_state.last_poll = None;
                }
                log::info!("DriftState: joined context = {}", membership.context_id);
            }
            _ => {}
        }
    }
    for ServerEventMessage(event) in server_events.read() {
        // Keep block traffic from invalidating every roster widget.
        let state = drift_state.bypass_change_detection();
        if state.turns.observe(event, &mut state.contexts) {
            drift_state.set_changed();
        }
        if matches!(event, kaijutsu_client::ServerEvent::Reconnected) {
            drift_state.last_poll = None;
        }
    }
}

/// Detect incoming drift blocks from `ServerEvent::BlockInserted` and create notifications.
fn detect_drift_arrival(
    mut drift_state: ResMut<DriftState>,
    mut events: MessageReader<ServerEventMessage>,
    time: Res<Time>,
) {
    for ServerEventMessage(event) in events.read() {
        if let kaijutsu_client::ServerEvent::BlockInserted { block, .. } = event
            && block.kind == BlockKind::Drift
        {
            let source_ctx = block
                .source_context
                .map(|c| c.short())
                .unwrap_or_else(|| "?".to_string());
            let preview: String = block.content.chars().take(40).collect();

            drift_state.notification = Some(DriftNotification {
                source_ctx: source_ctx.clone(),
                preview: preview.clone(),
                created_at: time.elapsed_secs_f64(),
            });

            log::info!("Drift arrived from @{}: {}...", source_ctx, preview);
        }
    }
}

/// Auto-dismiss stale notifications after NOTIFICATION_DURATION.
fn dismiss_stale_notifications(mut drift_state: ResMut<DriftState>, time: Res<Time>) {
    if let Some(ref notif) = drift_state.notification
        && time.elapsed_secs_f64() - notif.created_at > NOTIFICATION_DURATION
    {
        drift_state.notification = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_liveness_dock_follows_events_between_listings() {
        use kaijutsu_client::{ServerEvent, TurnOrigin};
        let context_id = ContextId::new();
        let principal_id = kaijutsu_types::PrincipalId::new();
        let turn_id = kaijutsu_types::TurnId::new();
        let context = crate::view::time_well::scene::tests::minimal_ctx(context_id);
        let mut app = App::new();
        app.insert_resource(DriftState { contexts: vec![context], ..Default::default() })
            .add_message::<ServerEventMessage>().add_message::<RpcResultMessage>()
            .add_systems(Update, update_drift_state);
        app.world_mut().write_message(ServerEventMessage(ServerEvent::TurnStarted {
            context_id, principal_id, turn_id,
        }));
        app.update();
        assert!(app.world().resource::<DriftState>().contexts[0].hud.turn_in_flight);
        let stale = RpcResultMessage::DriftContextsReceived {
            started: ListingStart::default(), contexts: app.world().resource::<DriftState>().contexts.clone(),
        };
        app.world_mut().write_message(ServerEventMessage(ServerEvent::TurnFailed {
            context_id, principal_id, turn_id, error: "stream ended".into(), origin: TurnOrigin::Interactive,
        }));
        app.update();
        assert!(!app.world().resource::<DriftState>().contexts[0].hud.turn_in_flight);
        app.world_mut().write_message(stale);
        app.update();
        let state = app.world().resource::<DriftState>();
        assert!(!state.contexts[0].hud.turn_in_flight);
        assert!(state.turns.changed_since_listing(context_id), "the old poll must not clear a failure lamp");
    }

    #[test]
    fn active_route_cold_join_needs_an_immediate_context_listing() {
        let context_id = ContextId::new();
        let mut app = App::new();
        app.init_resource::<DriftState>().add_message::<RpcResultMessage>().add_message::<ServerEventMessage>()
            .add_systems(Update, update_drift_state);
        app.world_mut().write_message(RpcResultMessage::ContextJoined {
            membership: kaijutsu_client::ContextMembership {
                context_id, kernel_id: kaijutsu_types::KernelId::new(), nick: "player".into(), instance: "test".into(),
            },
        });
        app.update();
        let state = app.world().resource::<DriftState>();
        assert_eq!(state.local_context_id, Some(context_id));
        assert!(state.poll_due(0.1));
    }
}
