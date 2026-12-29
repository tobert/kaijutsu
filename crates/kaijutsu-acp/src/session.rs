//! Sessions: ACP↔kj binding, event pump, and turn wait.
//!
//! One ACP session binds one context; the kernel keys it by the session id (`kj session attach --agent acp`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use agent_client_protocol::v1::schema::{SessionId, SessionNotification, SessionUpdate, StopReason};
use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use kaijutsu_client::{
    ContextChange, ContextDelivery, ContextInfo, ContextMirror, FeedEvent, ServerEvent, TurnOrigin,
};
use kaijutsu_client::rpc::KjCommandInfo;
use kaijutsu_types::{BlockId, ContextId};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::bridge::KernelBridge;
use crate::update::{UpdateMapper, acp_stop_reason};

/// A bound ACP session.
pub struct Session {
    pub context_id: ContextId,
    pub label: String,
    /// Shared with the pump task: the pump emits through it, the prompt
    /// handler arms echo suppression on it.
    pub mapper: Arc<Mutex<UpdateMapper>>,
    /// Held while mapper updates are computed and sent, and while a request
    /// that depends on them is sent: what the mapper records as sent is on
    /// the wire before anything ordered after it. Take it before `mapper`.
    pub emission: Mutex<()>,
    /// Exact command surface most recently advertised to this ACP session.
    /// Prompt classification never accepts a name outside this snapshot.
    commands: Mutex<Vec<KjCommandInfo>>,
    /// Closing this binding stops its event pump. The durable context remains
    /// in the kernel; ACP `session/delete` archives it separately.
    pump_stop: tokio::sync::watch::Sender<bool>,
}

impl Session {
    pub fn new(
        context_id: ContextId,
        label: String,
        mapper: UpdateMapper,
        commands: Vec<KjCommandInfo>,
    ) -> Self {
        let (pump_stop, _) = tokio::sync::watch::channel(false);
        Self {
            context_id,
            label,
            mapper: Arc::new(Mutex::new(mapper)),
            emission: Mutex::new(()),
            commands: Mutex::new(commands),
            pump_stop,
        }
    }

    pub fn commands(&self) -> Vec<KjCommandInfo> {
        self.commands.lock().clone()
    }

    /// Replace the advertised snapshot, returning whether it changed.
    pub fn replace_commands(&self, commands: Vec<KjCommandInfo>) -> bool {
        let mut current = self.commands.lock();
        if *current == commands {
            return false;
        }
        *current = commands;
        true
    }

    fn stop_pump(&self) {
        let _ = self.pump_stop.send(true);
    }
}

/// All bound sessions, keyed by ACP session id.
pub struct SessionRegistry {
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    /// Marked changed on every new binding, so the permission pump can
    /// offer an ask that had no session to carry it.
    binds: tokio::sync::watch::Sender<()>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self { sessions: Mutex::default(), binds: tokio::sync::watch::channel(()).0 }
    }
}

impl SessionRegistry {
    pub fn get(&self, id: &SessionId) -> Option<Arc<Session>> {
        self.sessions.lock().get(id).cloned()
    }

    /// Insert, returning `None` if this session was already bound (in which
    /// case the existing binding — and its pump — is kept).
    pub fn bind(&self, id: SessionId, session: Session) -> Option<Arc<Session>> {
        let mut map = self.sessions.lock();
        if map.contains_key(&id) {
            return None;
        }
        let session = Arc::new(session);
        map.insert(id, Arc::clone(&session));
        drop(map);
        self.binds.send_replace(());
        Some(session)
    }

    /// Remove a live ACP binding and tell its pump to stop. This does not
    /// alter the durable context; callers perform the kernel operation first.
    pub fn unbind(&self, id: &SessionId) -> Option<Arc<Session>> {
        let session = self.sessions.lock().remove(id)?;
        session.stop_pump();
        Some(session)
    }

    pub fn len(&self) -> usize {
        self.sessions.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Changes on every new binding.
    pub fn subscribe_binds(&self) -> tokio::sync::watch::Receiver<()> {
        self.binds.subscribe()
    }

    /// The session on this connection that is bound to `context`.
    pub fn session_id_of_context(&self, context: kaijutsu_types::ContextId) -> Option<SessionId> {
        self.sessions.lock().iter().find(|(_, s)| s.context_id == context).map(|(id, _)| id.clone())
    }

    /// One live ACP session to host a kernel-wide notification when the
    /// reviewed work belongs to a different context.
    pub fn any_session_id(&self) -> Option<SessionId> {
        self.sessions.lock().keys().next().cloned()
    }
}

/// Stream one context's blocks to an ACP client as `session/update`
/// notifications, forever.
///
/// Always returns `Ok(())`: this runs under `ConnectionTo::spawn`, where an
/// `Err` tears the whole ACP connection down. A pump that failed should stop
/// pumping, not hang up on the user.
pub async fn run_pump(
    bridge: KernelBridge,
    session: Arc<Session>,
    session_id: SessionId,
    cx: ConnectionTo<Client>,
    mut mirror: ContextMirror,
    mut feed_rx: mpsc::Receiver<FeedEvent>,
    replay_history: bool,
) -> Result<(), agent_client_protocol::Error> {
    let context_id = session.context_id;
    let mut pump_stop = session.pump_stop.subscribe();
    // Deletion can race the small bind→spawn window. A receiver subscribed
    // after `send(true)` considers the current value already seen, so check
    // it explicitly instead of waiting for another change that will not come.
    if *pump_stop.borrow() {
        tracing::info!(session = %session_id, "session already unbound; pump not started");
        return Ok(());
    }

    // Fetch usage before locking the mapper (`parking_lot::Mutex` across an RPC is unsafe).
    let usage_info = fetch_usage_info(&bridge, &session).await;
    {
        let _emission = session.emission.lock();
        let mut mapper = session.mapper.lock();
        let blocks = mirror.blocks();
        if replay_history {
            for block in blocks {
                for update in mapper.observe(block) {
                    let _ = cx.send_notification(SessionNotification::new(
                        session_id.clone(),
                        update,
                    ));
                }
            }
            // Emit plan and usage once at the end of replay rather than per block.
            if let Some(update) = mapper.build_plan(blocks) {
                let _ = cx.send_notification(SessionNotification::new(session_id.clone(), update));
            }
            if let Some(info) = &usage_info
                && let Some(update) = mapper.build_usage(info)
            {
                let _ = cx.send_notification(SessionNotification::new(session_id.clone(), update));
            }
        } else {
            for block in blocks {
                mapper.mark_seen(block);
            }
            mapper.baseline_plan(blocks);
            if let Some(info) = &usage_info {
                mapper.baseline_usage(info);
            }
        }
    }

    let mut text_poll = kaijutsu_client::context_feed::TextPollState::default();
    let mut poll_after = tokio::time::Instant::now();
    // `FeedEvent::Resubscribed`/`Terminated` handle lag loudly; `readText` pulls
    // live streaming deltas for open model blocks without re-snapshotting.
    loop {
        let requests = text_poll.requests_for(&mirror);
        let has_open = !requests.is_empty();
        tokio::select! {
            biased;
            stopped = pump_stop.changed() => {
                if stopped.is_err() || *pump_stop.borrow() {
                    tracing::info!(session = %session_id, "session unbound; pump exiting");
                    return Ok(());
                }
            }
            incoming = feed_rx.recv() => match incoming {
                Some(FeedEvent::Changed(delivery)) => {
                    for change in delivery.changes() {
                        match change {
                            ContextChange::BlockDeleted { block_id } => {
                                text_poll.note_block_deleted(block_id);
                            }
                            ContextChange::TextReplaced { block_id, .. } => {
                                text_poll.note_text_replaced(block_id);
                            }
                            ContextChange::BlockInserted { block, .. } => {
                                text_poll.note_block_inserted(block);
                            }
                            _ => {}
                        }
                    }
                    apply_delivery(&session, &session_id, &cx, &mut mirror, delivery);
                    poll_after = tokio::time::Instant::now();
                }
                Some(FeedEvent::Resubscribed) => {
                    // The actor already re-subscribed on `feed_rx`'s behalf;
                    // nothing published during the outage rides it. Switch the
                    // mirror to buffering mode and rehydrate on the SAME receiver.
                    tracing::warn!(
                        session = %session_id,
                        "context feed resubscribed after a reconnect; rehydrating"
                    );
                    mirror.begin_rehydrate();
                    match bridge.rehydrate_context(context_id).await {
                        Ok((blocks, version)) => {
                            if let Err(e) = mirror.apply_snapshot(blocks, version) {
                                tracing::error!(
                                    session = %session_id,
                                    error = %e,
                                    "snapshot apply after resubscribe failed; this session's stream is now stale"
                                );
                            } else {
                                catch_up(&bridge, &session, &session_id, &cx, &mirror, "reconnected").await;
                            }
                        }
                        Err(e) => tracing::error!(
                            session = %session_id,
                            error = %e,
                            "rehydrate after resubscribe failed; this session's stream is now stale"
                        ),
                    }
                }
                Some(FeedEvent::Terminated { reason, delivered_version }) => {
                    // Rule 28: the subscriber fell behind and the feed will
                    // not resume on this receiver — re-subscribe from
                    // scratch, on a brand-new receiver, and rehydrate.
                    tracing::warn!(
                        session = %session_id,
                        ?reason,
                        delivered_version,
                        "context feed terminated (subscriber fell behind); re-subscribing"
                    );
                    match bridge.hydrate_context(context_id).await {
                        Ok((fresh, new_rx)) => {
                            mirror = fresh;
                            feed_rx = new_rx;
                            catch_up(&bridge, &session, &session_id, &cx, &mirror, "feed terminated").await;
                        }
                        Err(e) => tracing::error!(
                            session = %session_id,
                            error = %e,
                            "re-subscribe after termination failed; this session's stream is now stale"
                        ),
                    }
                }
                None => {
                    tracing::info!(session = %session_id, "context feed closed; pump exiting");
                    return Ok(());
                }
            },
            _ = tokio::time::sleep_until(poll_after), if has_open => {
                match bridge.actor().read_text(context_id, requests, 250).await {
                    Ok(response) => {
                        let (changed, needs_refetch) = text_poll.apply_response(&mut mirror, &response);
                        if !changed.is_empty() {
                            let _emission = session.emission.lock();
                            let mut mapper = session.mapper.lock();
                            for id in changed {
                                if let Some(block) = mirror.block(&id) {
                                    for update in mapper.observe(block) {
                                        let _ = cx.send_notification(SessionNotification::new(
                                            session_id.clone(),
                                            update,
                                        ));
                                    }
                                }
                            }
                        }
                        let wait_ms = if needs_refetch {
                            0
                        } else if !text_poll.requests_for(&mirror).is_empty() {
                            response.next_poll_ms.max(50)
                        } else {
                            response.next_poll_ms
                        };
                        poll_after = tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
                    }
                    Err(e) => {
                        tracing::debug!(session = %session_id, error = %e, "readText poll failed; backing off");
                        poll_after = tokio::time::Instant::now() + std::time::Duration::from_millis(400);
                    }
                }
            }
        }
    }
}

/// Apply one delivery to the mirror and send whatever `session/update`s it
/// produces. Thin I/O wrapper over [`deliver_updates`], which does the actual
/// work and is pure — see its doc comment.
fn apply_delivery(
    session: &Arc<Session>,
    session_id: &SessionId,
    cx: &ConnectionTo<Client>,
    mirror: &mut ContextMirror,
    delivery: ContextDelivery,
) {
    let _emission = session.emission.lock();
    for update in deliver_updates(session, session_id, mirror, delivery) {
        let _ = cx.send_notification(SessionNotification::new(session_id.clone(), update));
    }
}

/// Apply one delivery to the mirror, then translate every touched block once
/// after the full delivery lands so status+content fold into a single patch.
fn deliver_updates(
    session: &Arc<Session>,
    session_id: &SessionId,
    mirror: &mut ContextMirror,
    delivery: ContextDelivery,
) -> Vec<SessionUpdate> {
    let mut deleted = Vec::new();
    let mut touched = Vec::new();
    for change in delivery.changes() {
        match change {
            ContextChange::BlockDeleted { block_id } => deleted.push(*block_id),
            ContextChange::BlockInserted { block, .. } => touched.push(block.id),
            ContextChange::BlockMoved { block_id, .. }
            | ContextChange::TextReplaced { block_id, .. }
            | ContextChange::StatusChanged { block_id, .. }
            | ContextChange::CollapsedChanged { block_id, .. }
            | ContextChange::ExcludedChanged { block_id, .. }
            | ContextChange::MetadataChanged { block_id, .. }
            | ContextChange::OutputChanged { block_id, .. } => touched.push(*block_id),
            // Styling only. ACP sends plain text, so a span reprojection
            // changes nothing this client would emit — the mirror still
            // folds it in below, we just owe the peer no update for it.
            ContextChange::SpansChanged { .. } => {}
        }
    }

    if let Err(e) = mirror.receive(delivery) {
        tracing::error!(
            session = %session_id,
            error = %e,
            "context mirror refused a delivery; this session's stream is now stale"
        );
        return Vec::new();
    }

    let mut seen = HashSet::new();
    touched.retain(|id| seen.insert(*id));
    // A deletion always makes the plan worth rebuilding. `build_plan` is
    // self-deduplicating (see its doc comment), so a non-Task delete costs
    // one no-op diff and sends nothing.
    let mut plan_dirty = !deleted.is_empty();

    let mut mapper = session.mapper.lock();
    for id in &deleted {
        mapper.forget(*id);
    }
    let mut updates = Vec::new();
    for id in &touched {
        let Some(block) = mirror.block(id) else { continue };
        updates.extend(mapper.observe(block));
        if mapper.note_task(block) {
            plan_dirty = true;
        }
    }
    if plan_dirty
        && let Some(plan) = mapper.build_plan(mirror.blocks())
    {
        updates.push(plan);
    }
    updates
}

/// Best-effort fetch of the context's current usage/window info.
async fn fetch_usage_info(bridge: &KernelBridge, session: &Session) -> Option<ContextInfo> {
    match bridge.actor().resolve_context_label(&session.label).await {
        Ok(Some(info)) => Some(info),
        Ok(None) => {
            tracing::warn!(
                context = %session.context_id.short(),
                label = %session.label,
                "context vanished while fetching usage info; skipping this usage update"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                context = %session.context_id.short(),
                error = %e,
                "usage info fetch failed; skipping this usage update"
            );
            None
        }
    }
}

/// Emit the `session/update` usage gauge once at a turn boundary (best-effort).
async fn emit_usage_update(
    bridge: &KernelBridge,
    session: &Arc<Session>,
    session_id: &SessionId,
    cx: &ConnectionTo<Client>,
) {
    let Some(info) = fetch_usage_info(bridge, session).await else {
        return;
    };
    if let Some(update) = session.mapper.lock().build_usage(&info) {
        let _ = cx.send_notification(SessionNotification::new(session_id.clone(), update));
    }
}

/// Catch the client up after a fresh mirror replaces a stale one
/// (`FeedEvent::Resubscribed` or `Terminated`).
///
/// The mapper's high-water marks are kept (pruned only for blocks no longer
/// live), and every block in the fresh mirror is re-observed — `observe()`
/// emits exactly each block's unseen tail plus any tool-call create/patch not
/// yet announced, so the client receives whatever the gap held and nothing
/// twice. Same treatment for the usage gauge: a resync is exactly the kind
/// of gap that could hide a turn's worth of usage change, so it refreshes
/// unconditionally alongside the plan rebuild — `build_usage`'s own dedup
/// keeps it silent when nothing moved.
async fn catch_up(
    bridge: &KernelBridge,
    session: &Arc<Session>,
    session_id: &SessionId,
    cx: &ConnectionTo<Client>,
    mirror: &ContextMirror,
    reason: &str,
) {
    let blocks = mirror.blocks();
    let usage_info = fetch_usage_info(bridge, session).await;
    let emission = session.emission.lock();
    let updates: Vec<_> = {
        let mut mapper = session.mapper.lock();
        let live: HashSet<BlockId> = blocks.iter().map(|b| b.id).collect();
        mapper.retain_marks(|id| live.contains(id));
        let mut updates: Vec<_> = blocks.iter().flat_map(|b| mapper.observe(b)).collect();
        // Same idempotence contract as `observe()`: rebuilding the plan from
        // unchanged task state is a no-op, so a rehydrate over a gap with no
        // task activity stays silent.
        if let Some(plan) = mapper.build_plan(blocks) {
            updates.push(plan);
        }
        if let Some(info) = &usage_info
            && let Some(usage) = mapper.build_usage(info)
        {
            updates.push(usage);
        }
        updates
    };
    let emitted = updates.len();
    for update in updates {
        let _ = cx.send_notification(SessionNotification::new(session_id.clone(), update));
    }
    drop(emission);
    tracing::warn!(
        session = %session_id,
        context = %session.context_id.short(),
        reason,
        emitted,
        "rehydrated the context mirror; emitted catch-up updates covering the gap"
    );
}

/// Why a turn wait ended.
#[derive(Debug)]
pub enum TurnOutcome {
    Stopped(StopReason),
    /// The turn itself broke. Distinct from a stop reason on purpose — ACP has
    /// no "failed" stop, so this becomes a JSON-RPC error rather than a
    /// successful turn that quietly produced nothing.
    Failed(String),
}

/// Quiet window before polling kernel turn-liveness directly.
/// Unconditional on quiet (not gated on client `Lagged`) because upstream
/// kernel `FlowBus` drops are invisible to the SSH client stream.
const TURN_WAIT_QUIET: std::time::Duration = std::time::Duration::from_secs(3);

/// True when no turn is in flight and a model block exists at or after `prompt`
/// (guarding against the brief window before the model's first block appears).
fn turn_ran_and_settled(
    blocks: &[kaijutsu_types::BlockSnapshot],
    prompt: &BlockId,
    turn_in_flight: bool,
) -> bool {
    use kaijutsu_types::Role;
    if turn_in_flight {
        return false;
    }
    let Some(prompt_at) = blocks.iter().find(|b| b.id == *prompt).map(|b| b.created_at) else {
        // Our own prompt block isn't visible yet — nothing has settled.
        return false;
    };
    blocks
        .iter()
        .any(|b| b.role == Role::Model && b.id != *prompt && b.created_at >= prompt_at)
}

/// Submit a prompt and wait for the turn to finish.
///
/// Subscribes before writing so fast refusals are not missed; quiet windows
/// poll kernel turn-liveness + block state to recover from dropped bus events.
pub async fn run_turn(
    bridge: &KernelBridge,
    session: &Arc<Session>,
    session_id: &SessionId,
    cx: &ConnectionTo<Client>,
    text: &str,
) -> anyhow::Result<TurnOutcome> {
    let context_id = session.context_id;
    let mut events = bridge.actor().subscribe_events();

    session.mapper.lock().arm_echo_suppression();
    let block_id = bridge.send_prompt(context_id, text).await?;
    session.mapper.lock().suppress(block_id);
    tracing::debug!(context = %context_id.short(), block = %block_id, "prompt submitted");

    loop {
        let incoming = match tokio::time::timeout(TURN_WAIT_QUIET, events.recv()).await {
            Ok(r) => r,
            Err(_quiet) => {
                // Stream is quiet — poll ground truth: the kernel's
                // turn-liveness flag (the model round trip block status
                // can't see) and the block log (the ran-guard). A failed
                // poll of either means "keep waiting", never "turn ended" —
                // a wedged RPC must not end someone's turn.
                let turn_in_flight = match bridge.actor().turn_in_flight(context_id).await {
                    Ok(in_flight) => in_flight,
                    Err(e) => {
                        tracing::warn!(
                            context = %context_id.short(),
                            error = %e,
                            "quiet-poll turn-liveness check failed; continuing to wait"
                        );
                        continue;
                    }
                };
                match bridge.actor().get_all_blocks(context_id).await {
                    Ok(blocks) if turn_ran_and_settled(&blocks, &block_id, turn_in_flight) => {
                        tracing::warn!(
                            context = %context_id.short(),
                            "turn wait resolved by quiet-poll: the kernel reports \
                             no turn in flight and the model has replied, but no \
                             completion event arrived (dropped on the lossy bus); \
                             reporting end_turn (exact stop reason unrecoverable \
                             until the kernel catch-up story)"
                        );
                        settle_delivery(bridge, session, context_id).await;
                        emit_usage_update(bridge, session, session_id, cx).await;
                        return Ok(TurnOutcome::Stopped(StopReason::EndTurn));
                    }
                    Ok(_) => continue, // not started or still executing; keep waiting
                    Err(e) => {
                        tracing::warn!(
                            context = %context_id.short(),
                            error = %e,
                            "quiet-poll failed; continuing to wait"
                        );
                        continue;
                    }
                }
            }
        };
        match incoming {
            Ok(ServerEvent::TurnCompleted {
                context_id: ctx,
                stop_reason,
                origin,
                ..
            }) if ctx == context_id && origin == TurnOrigin::Interactive => {
                settle_delivery(bridge, session, context_id).await;
                emit_usage_update(bridge, session, session_id, cx).await;
                return Ok(TurnOutcome::Stopped(acp_stop_reason(stop_reason)));
            }
            Ok(ServerEvent::TurnFailed {
                context_id: ctx,
                error,
                origin,
                ..
            }) if ctx == context_id && origin == TurnOrigin::Interactive => {
                return Ok(TurnOutcome::Failed(error));
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                // Informational only — quiet-polling runs regardless, and a
                // kernel-side drop never surfaces here anyway.
                tracing::warn!(
                    context = %context_id.short(),
                    dropped = n,
                    "turn wait lagged locally; quiet-poll will recover if the \
                     completion was in the window"
                );
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                anyhow::bail!("kernel event stream closed while waiting for the turn");
            }
        }
    }
}

/// Wait briefly for the event pump's delivery to catch up with the kernel
/// before responding to `session/prompt`, since `TurnCompleted` rides a
/// separate lane from block text.
pub(crate) async fn settle_delivery(
    bridge: &KernelBridge,
    session: &Arc<Session>,
    context_id: ContextId,
) {
    const SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(100);
    const SETTLE_MAX_POLLS: u32 = 20; // 2s ceiling
    let mut waiting_on = None;
    for _ in 0..SETTLE_MAX_POLLS {
        match bridge.actor().get_all_blocks(context_id).await {
            Ok(blocks) => {
                match session.mapper.lock().first_undelivered(&blocks) {
                    None => return,
                    Some(b) => waiting_on = Some(format!("{:?} {:?} {}", b.kind, b.status, b.id)),
                }
            }
            Err(e) => {
                tracing::warn!(
                    context = %context_id.short(),
                    error = %e,
                    "settle-delivery poll failed; responding without settling"
                );
                return;
            }
        }
        tokio::time::sleep(SETTLE_POLL).await;
    }
    tracing::warn!(
        context = %context_id.short(),
        waiting_on = waiting_on.as_deref().unwrap_or("-"),
        "prompt response sent before delivery fully settled (2s ceiling); \
         the pump will still deliver the remainder as it drains the feed"
    );
}

/// Let the event pump publish a kj command's ToolResult before the ACP prompt
/// response closes the client's turn widget.
///
/// `command_block_id` is `None` only for a quiet `executeKj` run, which ACP
/// never issues on this path (`bridge.kernel.execute_kj` always runs loud) —
/// `None` here means that invariant broke, so this settles nothing and warns
/// rather than waiting on a block that was never authored.
pub(crate) async fn settle_command_delivery(
    bridge: &KernelBridge,
    session: &Arc<Session>,
    command_block_id: Option<BlockId>,
) {
    let Some(command_block_id) = command_block_id else {
        tracing::warn!(
            context = %session.context_id.short(),
            "settle_command_delivery called with no command_block_id (quiet executeKj on a player command path?)"
        );
        return;
    };
    const SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(100);
    const SETTLE_MAX_POLLS: u32 = 20;
    for _ in 0..SETTLE_MAX_POLLS {
        match bridge.actor().get_all_blocks(session.context_id).await {
            Ok(blocks) => {
                if session
                    .mapper
                    .lock()
                    .delivered_tool_result(&blocks, command_block_id)
                {
                    return;
                }
            }
            Err(e) => {
                tracing::warn!(
                    context = %session.context_id.short(),
                    error = %e,
                    "command settle-delivery poll failed"
                );
                return;
            }
        }
        tokio::time::sleep(SETTLE_POLL).await;
    }
    tracing::warn!(
        context = %session.context_id.short(),
        command = %command_block_id,
        "command response sent before its tool result was delivered (2s ceiling)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::PrincipalId;
    use kaijutsu_types::{BlockKind, BlockSnapshotBuilder, Role};

    fn ctx() -> ContextId {
        ContextId::new()
    }

    fn session(context_id: ContextId) -> Session {
        Session::new(
            context_id,
            "test".into(),
            UpdateMapper::new(SessionId::new("s")),
            Vec::new(),
        )
    }

    #[test]
    fn a_session_binds_exactly_once() {
        let reg = SessionRegistry::default();
        let id = SessionId::new("s");
        assert!(reg.bind(id.clone(), session(ctx())).is_some());
        assert!(
            reg.bind(id.clone(), session(ctx())).is_none(),
            "re-binding must keep the existing pump, not start a second one"
        );
        assert_eq!(reg.len(), 1);
        assert!(reg.get(&id).is_some());
    }

    #[test]
    fn an_unknown_session_is_not_found() {
        let reg = SessionRegistry::default();
        assert!(reg.get(&SessionId::new("nope")).is_none());
        assert!(reg.is_empty());
    }

    #[test]
    fn unbinding_removes_the_session_and_stops_its_pump() {
        let reg = SessionRegistry::default();
        let id = SessionId::new("s");
        let bound = reg.bind(id.clone(), session(ctx())).unwrap();
        let stop = bound.pump_stop.subscribe();

        assert!(reg.unbind(&id).is_some());
        assert!(reg.get(&id).is_none());
        assert!(*stop.borrow());
        assert!(reg.unbind(&id).is_none(), "retrying an unbind is harmless");
    }

    /// ACP rendering takes typed `ContextChange`s via `ContextMirror`.
    #[test]
    fn a_text_change_reaches_acp_rendering_with_no_text_engine_involved() {
        let c = ctx();
        let snap = BlockSnapshotBuilder::new(BlockId::new(c, PrincipalId::new(), 1), BlockKind::Text)
            .role(Role::Model)
            .content("")
            .build();
        let id = snap.id;

        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![snap], 1).unwrap();

        let s = Arc::new(session(c));
        let sid = SessionId::new("s");
        // The text write and the completion are two kernel mutations, so two
        // versions — one delivery, which is the property: a client never sees
        // a finished turn with its text missing.
        let delivery = ContextDelivery {
            context_id: c,
            version: 3,
            events: vec![
                kaijutsu_client::context_feed::VersionedChange {
                    version: 2,
                    change: ContextChange::TextReplaced {
                        block_id: id,
                        content: "hello from the feed".into(),
                    },
                },
                kaijutsu_client::context_feed::VersionedChange {
                    version: 3,
                    change: ContextChange::StatusChanged {
                        block_id: id,
                        status: kaijutsu_types::Status::Done,
                    },
                },
            ],
        };

        let updates = deliver_updates(&s, &sid, &mut mirror, delivery);
        assert_eq!(updates.len(), 1, "one agent-message chunk: {updates:?}");
        let SessionUpdate::AgentMessageChunk(chunk) = &updates[0] else {
            panic!("expected an agent message chunk, got {:?}", updates[0]);
        };
        let agent_client_protocol::v1::schema::ContentBlock::Text(text) = &chunk.content else {
            panic!("expected text content, got {:?}", chunk.content);
        };
        assert_eq!(text.text, "hello from the feed");

        // The mirror itself now holds the kernel's text — reached purely by
        // applying typed `ContextChange`s, never by decoding a storage-engine op.
        assert_eq!(mirror.block(&id).unwrap().content, "hello from the feed");
        assert_eq!(
            mirror.version(),
            3,
            "the mirror advances to the LAST event's version, not the first"
        );
    }

    /// The quiet-poll's full verdict. The ran-guard is what makes trusting
    /// the kernel's `turn_in_flight` answer safe: idle-before-the-model-
    /// speaks must NOT resolve, and the prompt block alone is not evidence
    /// the turn ran. A turn the kernel reports as in flight never resolves,
    /// regardless of what the block log shows — block status is blind to
    /// the live LLM round trip the kernel flag exists to catch.
    #[test]
    fn quiet_poll_requires_a_model_response_and_no_turn_in_flight() {
        use kaijutsu_types::Status;
        let c = ctx();
        let bridge_p = PrincipalId::new();
        let model_p = PrincipalId::new();
        let mk = |p: PrincipalId, seq: u64, role: Role, status: Status, at: u64| {
            let mut b = BlockSnapshotBuilder::new(BlockId::new(c, p, seq), BlockKind::Text)
                .role(role)
                .status(status)
                .build();
            b.created_at = at;
            b
        };
        let prompt = mk(bridge_p, 1, Role::User, Status::Done, 100);
        let prompt_id = prompt.id;

        // Submitted but the model hasn't spoken: no turn in flight, yet NOT
        // settled — a model block after the prompt is required.
        assert!(!turn_ran_and_settled(std::slice::from_ref(&prompt), &prompt_id, false));
        // Prompt not even visible yet: not settled.
        assert!(!turn_ran_and_settled(&[], &prompt_id, false));
        // Model replied and the kernel confirms no turn in flight: settled.
        let reply = mk(model_p, 1, Role::Model, Status::Done, 200);
        assert!(turn_ran_and_settled(
            &[prompt.clone(), reply.clone()],
            &prompt_id,
            false
        ));
        // Model replied, but the kernel reports a turn in flight (a tool
        // call still running, or a follow-up round trip in progress): not
        // settled, regardless of block state.
        assert!(!turn_ran_and_settled(
            &[prompt.clone(), reply.clone()],
            &prompt_id,
            true
        ));
        // A model block from BEFORE our prompt (prior turn) is not evidence.
        let stale = mk(model_p, 0, Role::Model, Status::Done, 50);
        assert!(!turn_ran_and_settled(&[prompt, stale], &prompt_id, false));
    }
}
