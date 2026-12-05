//! Model streaming and the tool-call loop.
//!
//! Resolves a turn's identity, provider, tools, and instructions, then streams
//! provider events into blocks and dispatches tool calls through the broker.
//! Interactive and headless callers share `spawn_llm_for_prompt`.

#[cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;
use futures::FutureExt;

use kaijutsu_types::shell_envelope::ShellEnvelope;
use kaijutsu_types::{BlockKind, ContentType, Role, Status, summarize_thinking};
use crate::flows::{TurnFlow, TurnOrigin, TurnStopReason};
use crate::kernel_db::KernelDb;
use crate::llm::stream::{
    BuildOpts, CacheTarget, RetryDisposition, StreamError, StreamErrorKind,
    StreamEvent, apply_tunables, longest_cache_ttl_secs,
};
use crate::llm::SlotTunables;
use crate::llm::{ContentBlock, LlmError, ToolDefinition};
use crate::mcp::{McpError, PolicyError};
use crate::{Kernel, LlmMessage, Provider, SharedBlockStore};
use kaijutsu_types::ToolKind as TypesToolKind;
use kaijutsu_types::{ContextId, PrincipalId};

use crate::runtime::interrupt::ContextInterruptState;
use super::turn_state::{ConversationCache, TurnLease};

#[derive(Debug, thiserror::Error)]
enum StreamFailure {
    #[error("Could not persist model output: {0}")]
    Persistence(#[from] crate::block_store::BlockStoreError),
    #[error("Invalid provider stream: {0}")]
    Protocol(String),
    #[error("Could not deliver input to the running turn: {0}")]
    LiveInput(String),
    #[error("Could not write the turn record: {0}")]
    TurnRecord(String),
    #[error("Could not read the context's working directory; no tools in this batch ran: {0}")]
    ToolCwd(String),
}

#[derive(Clone, Copy)]
enum OpenContent {
    Thinking(kaijutsu_types::BlockId),
    Text(kaijutsu_types::BlockId),
}

impl OpenContent {
    fn id(self) -> kaijutsu_types::BlockId {
        match self { Self::Thinking(id) | Self::Text(id) => id }
    }
}

/// A provider's record of a block as `BlockSnapshot::provider_payload` holds it.
fn provider_payload(raw: &crate::llm::ProviderRaw) -> String {
    serde_json::to_string(raw).expect("a provider record serializes")
}

/// Check framing before accepting bytes or dispatching a provider's tool call.
fn validate_content_event(open: Option<OpenContent>, event: &StreamEvent) -> Result<(), StreamFailure> {
    let valid = match event {
        StreamEvent::ThinkingDelta(_) | StreamEvent::ThinkingEnd { .. } => matches!(open, Some(OpenContent::Thinking(_))),
        StreamEvent::TextDelta(_) | StreamEvent::TextCitations(_) | StreamEvent::TextEnd => {
            matches!(open, Some(OpenContent::Text(_)))
        }
        StreamEvent::ThinkingStart | StreamEvent::TextStart | StreamEvent::ToolUse { .. }
            | StreamEvent::ToolUseInvalid { .. }
            | StreamEvent::HostedCall { .. } | StreamEvent::HostedResult { .. }
            | StreamEvent::Done { .. } => open.is_none(),
        StreamEvent::ToolResult { .. } => return Err(StreamFailure::Protocol("provider emitted ToolResult; only the runtime authors tool results".into())),
        StreamEvent::Error(_) => true,
    };
    if valid { return Ok(()); }
    let event_name = match event {
        StreamEvent::ThinkingStart => "ThinkingStart", StreamEvent::ThinkingDelta(_) => "ThinkingDelta",
        StreamEvent::ThinkingEnd { .. } => "ThinkingEnd", StreamEvent::TextStart => "TextStart",
        StreamEvent::TextDelta(_) => "TextDelta", StreamEvent::TextEnd => "TextEnd",
        StreamEvent::TextCitations(_) => "TextCitations",
        StreamEvent::HostedCall { .. } => "HostedCall", StreamEvent::HostedResult { .. } => "HostedResult",
        StreamEvent::ToolUse { .. } => "ToolUse", StreamEvent::ToolUseInvalid { .. } => "ToolUseInvalid",
        StreamEvent::ToolResult { .. } => "ToolResult", StreamEvent::Done { .. } => "Done", StreamEvent::Error(_) => "Error",
    };
    let state = match open { Some(OpenContent::Thinking(_)) => "an open thinking block",
        Some(OpenContent::Text(_)) => "an open text block", None => "no open content block" };
    Err(StreamFailure::Protocol(format!("{event_name} is invalid with {state}; providers must bracket matching content and close it before tools or Done")))
}

/// Record a startup failure after the prompt so readers see why no turn ran.
fn insert_pre_stream_error_block(
    documents: &SharedBlockStore,
    context_id: ContextId,
    after_block_id: &kaijutsu_types::BlockId,
    detail: &str,
) {
    let payload = kaijutsu_types::ErrorPayload {
        category: kaijutsu_types::ErrorCategory::Stream,
        severity: kaijutsu_types::ErrorSeverity::Error,
        code: None,
        detail: Some(detail.to_string()),
        span: None,
        source_kind: None,
    };
    let summary = payload.summary_line();
    if let Err(e) = documents.insert_error_block_as(
        context_id,
        after_block_id,
        &payload,
        summary,
        Some(PrincipalId::system()),
    ) {
        tracing::warn!("Failed to insert pre-stream error block: {}", e);
    }
}

/// Fraction of the context window that triggers an advisory warning (0.9 leaves headroom
/// because bytes/4 undercounts code-heavy text).
const CONTEXT_WARNING_THRESHOLD: f64 = 0.9;

/// Warn-and-send size check when estimated tokens reach `CONTEXT_WARNING_THRESHOLD` of `window`.
/// Skips silently when `window` is `None` (no fabricated denominator) and never blocks or trims.
fn warn_if_near_context_window(
    documents: &SharedBlockStore,
    context_id: ContextId,
    after_block_id: &kaijutsu_types::BlockId,
    messages: &[LlmMessage],
    provider_name: &str,
    model_name: &str,
    window: Option<u64>,
) {
    let Some(window) = window else {
        return;
    };
    let estimate = crate::estimate_tokens(messages);
    let threshold = (window as f64 * CONTEXT_WARNING_THRESHOLD) as u64;
    if estimate < threshold {
        return;
    }
    let pct = if window == 0 {
        100.0
    } else {
        (estimate as f64 / window as f64) * 100.0
    };
    let detail = format!(
        "conversation is an estimated ~{estimate} tokens against {model_name}'s {window}-token \
         window (~{pct:.0}%). The turn was sent anyway; the provider is the hard limit. \
         Remedies: exclude large blocks then fork; `kj fork --compact`; if this model's window \
         is wrong, re-pin it with \
         `kj backend model set {provider_name} {model_name} --context-window <N>` and rotate \
         the context to bind it."
    );
    tracing::warn!("{detail}");

    // Best-effort advisory trace block; must not fail or stall the turn.
    if let Err(e) = documents.insert_block_as(
        context_id,
        None,
        Some(after_block_id),
        kaijutsu_types::Role::System,
        kaijutsu_types::BlockKind::Trace,
        detail,
        kaijutsu_types::Status::Done,
        kaijutsu_types::ContentType::Plain,
        Some(PrincipalId::system()),
    ) {
        tracing::warn!("Failed to insert context-size warning Trace block: {e}");
    }
}

/// Report cache-read and thinking-drop cost when a request does not extend the previous one.
/// Windowed contexts log only; others emit a best-effort `Trace` block.
fn report_divergence(
    documents: &SharedBlockStore,
    context_id: ContextId,
    after_block_id: &kaijutsu_types::BlockId,
    divergence: &crate::llm::prefix::Divergence,
    windowed: bool,
) {
    let crate::llm::prefix::Divergence { at, messages, tokens_after, thinking_after } = *divergence;
    let place = match at {
        None => "its system prompt or tools changed".to_string(),
        Some(i) => format!("it differs from message {} of {messages}", i + 1),
    };
    let detail = format!(
        "This request does not extend the previous one: {place}. About {tokens_after} tokens from \
         there are sent without a cache read, and {thinking_after} thinking block(s) from there are \
         dropped by a provider that binds thinking to the conversation. Excluding or editing an \
         earlier block, or a sliding window, causes this; `kj context turns` shows the cache \
         reads and writes that resulted."
    );
    if windowed {
        tracing::info!(%context_id, "{detail}");
        return;
    }
    tracing::warn!(%context_id, "{detail}");
    if let Err(e) = documents.insert_block_as(
        context_id,
        None,
        Some(after_block_id),
        kaijutsu_types::Role::System,
        kaijutsu_types::BlockKind::Trace,
        detail,
        kaijutsu_types::Status::Done,
        kaijutsu_types::ContentType::Plain,
        Some(PrincipalId::system()),
    ) {
        tracing::warn!("Failed to insert divergence Trace block: {e}");
    }
}

/// Raw usage counts as reported by the provider (see [`crate::RawUsage`]).
fn raw_usage(
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    extra: &Option<crate::llm::UsageExtra>,
) -> crate::RawUsage {
    use crate::llm::UsageExtra;
    let (cache_read, cache_write, cache_write_1h, reasoning) = match extra {
        Some(UsageExtra::OpenAiCompat(d)) => (d.prompt_cache_hit_tokens, d.prompt_cache_write_tokens, 0, d.reasoning_tokens),
        Some(UsageExtra::Claude(c)) => (
            c.cache_read_input_tokens,
            c.cache_creation_input_tokens,
            c.cache_creation_1h_input_tokens,
            0,
        ),
        // A held prefix is the council server's cache hit.
        Some(UsageExtra::Council(m)) => (m.kept, 0, 0, 0),
        Some(UsageExtra::Gemini(g)) => (g.cached_content_tokens, 0, 0, g.thoughts_tokens),
        None => (0, 0, 0, 0),
    };
    crate::RawUsage {
        input: input_tokens.unwrap_or(0),
        output: output_tokens.unwrap_or(0),
        cache_read,
        cache_write,
        cache_write_1h,
        reasoning,
    }
}

fn usage_log_suffix(extra: &Option<crate::llm::UsageExtra>) -> String {
    use crate::llm::UsageExtra;
    match extra {
        Some(UsageExtra::Claude(c)) => format!(
            ", cache_read={}, cache_write={}",
            c.cache_read_input_tokens, c.cache_creation_input_tokens
        ),
        Some(UsageExtra::OpenAiCompat(d)) if d.prompt_cache_write_tokens > 0 => format!(
            ", cache_hit={}, cache_miss={}, cache_write={}",
            d.prompt_cache_hit_tokens, d.prompt_cache_miss_tokens, d.prompt_cache_write_tokens
        ),
        Some(UsageExtra::OpenAiCompat(d)) => format!(
            ", cache_hit={}, cache_miss={}",
            d.prompt_cache_hit_tokens, d.prompt_cache_miss_tokens
        ),
        Some(UsageExtra::Council(m)) => format!(
            ", kept={}, fed={}, first_token_ms={}, wall_ms={}{}",
            m.kept,
            m.fed,
            m.first_token_ms,
            m.wall_ms,
            m.seed.map(|s| format!(", seed={s}")).unwrap_or_default()
        ),
        Some(UsageExtra::Gemini(g)) => format!(
            ", cached_tokens={}, thoughts_tokens={}",
            g.cached_content_tokens, g.thoughts_tokens
        ),
        None => String::new(),
    }
}

fn takes_live_input(interrupt: &ContextInterruptState, turn_lease: &TurnLease) -> bool {
    !interrupt.cancel.is_cancelled()
        && !interrupt.stop_after_turn.load(std::sync::atomic::Ordering::Relaxed)
        && !interrupt.signoff_requested()
        && !turn_lease.owes_timed_delivery()
}

/// Where a turn delivers input it has not read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// After a tool round's results. Any pending input triggers it.
    ToolRound,
    /// After the final inference. Only input whose wake continues a turn
    /// triggers it.
    FinalInference,
    /// With a kernel instruction the turn just recorded, which always
    /// triggers it.
    Instruction,
}

/// Deliver input that arrived mid-turn after `write_point`, updating `write_point` and `carried`.
#[allow(clippy::too_many_arguments)]
async fn deliver_live_input(
    kernel: &Kernel,
    documents: &SharedBlockStore,
    kernel_db: &Arc<parking_lot::Mutex<KernelDb>>,
    media_slots: &crate::model_resolution::TurnMediaSlots,
    context_id: ContextId,
    turn_id: kaijutsu_types::TurnId,
    mailbox: &crate::ConversationMailbox,
    media_cache: &crate::llm::media_cache::MediaBase64Cache,
    messages: &mut Vec<LlmMessage>,
    write_point: &mut kaijutsu_types::BlockId,
    carried: &mut Vec<kaijutsu_types::BlockId>,
    point: Delivery,
) -> Result<bool, StreamFailure> {
    let pending = kernel.turns().pending_inputs(context_id, turn_id);
    let wanted = match point {
        Delivery::ToolRound => !pending.is_empty(),
        Delivery::FinalInference => pending.iter().any(|input| input.wake.continues_turn()),
        Delivery::Instruction => true,
    };
    if !wanted { return Ok(false) }
    let blocks = documents.block_snapshots(context_id)
        .map_err(|error| StreamFailure::LiveInput(error.to_string()))?;
    let tail = mailbox.live_tail(&blocks, write_point).map_err(StreamFailure::LiveInput)?;
    // Input the turn cannot reach stays pending, and the turn's end handles
    // it by its wake.
    carried.extend(tail.delivered.iter().copied());
    carried.extend(pending.iter().map(|input| input.block).filter(|block| mailbox.has_seen(block)));
    let Some(last) = tail.delivered.last().copied() else { return Ok(false) };
    *write_point = last;
    let mut delivered = tail.messages;
    if delivered.is_empty() {
        return Ok(false);
    }
    crate::llm::resolve_turn_media(
        &mut delivered,
        kernel.cas().clone(),
        Some(media_cache),
        kernel_db,
        documents,
        media_slots,
    )
    .await;
    tracing::info!(%context_id, blocks = tail.delivered.len(), messages = delivered.len(),
        "Delivered input to the running turn");
    crate::llm::hydrate::append_delivered(messages, delivered);
    Ok(true)
}

/// Handle input a finished turn accepted but never delivered, by its wake.
/// The newest submit starts the next turn; a completion notice then runs its
/// own continuation check, which yields to that turn. A drift waits in the
/// log. A failure is recorded after the input it concerns.
async fn wake_undelivered_input(
    kernel: &Arc<Kernel>, documents: &SharedBlockStore, context_id: ContextId,
    undelivered: Vec<super::turn_state::LiveInput>,
) -> Option<Box<dyn std::any::Any + Send>> {
    use super::turn_state::Wake;
    let mut failures = Vec::new();
    let submit = undelivered.iter().rev().find_map(|input| match &input.wake {
        Wake::Submit { principal, session } => Some((input.block, *principal, *session)),
        _ => None,
    });
    if let Some((block, principal, session)) = submit
        && let Err(error) = super::prompt::follow_up(kernel, context_id, block, principal, session)
    {
        failures.push((block, format!("Input sent during the turn could not start the next turn: {error}")));
    } else if submit.is_none() {
        let ping = undelivered.iter().rev().find_map(|input| match &input.wake {
            Wake::Ping { principal } => Some((input.block, *principal)),
            _ => None,
        });
        if let Some((block, principal)) = ping {
            let request = super::turn_request::TurnRequest {
                context_id,
                after_block_id: block,
                content: String::new(),
                principal_id: principal,
                continuation_epoch: None,
                score: None,
            };
            if let Err(error) = kernel.request_turn_if_idle(request) {
                tracing::debug!(%context_id, %error, "ping follow-up turn was not admitted");
            }
        }
    }
    for input in &undelivered {
        if let Wake::Completion { source, .. } = &input.wake
            && let Err(error) = super::completion_notice::resume_after_turn(kernel, source).await
        {
            failures.push((input.block, format!("A completion that arrived during the turn could not resume it: {error}")));
        }
    }
    let mut panicked = None;
    for (block, error) in failures {
        tracing::error!(%context_id, %error);
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            insert_pre_stream_error_block(documents, context_id, &block, &error))) {
            tracing::error!(%context_id, "recording the undelivered-input diagnostic panicked");
            panicked.get_or_insert(panic);
        }
    }
    panicked
}

/// Hydrate the conversation for one turn; fails the turn with an Error block on read failure.
fn hydrate_messages(
    documents: &SharedBlockStore,
    context_id: ContextId,
    after_block_id: &mut kaijutsu_types::BlockId,
    mailbox: &mut crate::ConversationMailbox,
    // `(marker, window)` bounds hydration to `[0, marker] ∪ last-window`; `None` hydrates all.
    policy: Option<(kaijutsu_types::BlockId, u32)>,
) -> Result<Vec<LlmMessage>, ()> {
    let read = documents.block_snapshots(context_id);
    handle_hydration_outcome(documents, context_id, after_block_id, read, mailbox, policy)
}

/// Separate from [`hydrate_messages`] so tests can inject a read error with a live document.
fn handle_hydration_outcome(
    documents: &SharedBlockStore,
    context_id: ContextId,
    after_block_id: &mut kaijutsu_types::BlockId,
    read: crate::BlockStoreResult<Vec<kaijutsu_types::BlockSnapshot>>,
    mailbox: &mut crate::ConversationMailbox,
    policy: Option<(kaijutsu_types::BlockId, u32)>,
) -> Result<Vec<LlmMessage>, ()> {
    match read {
        Ok(blocks) => {
            let snapshot = match policy {
                // Windowed contexts rebuild `[0, marker] ∪ last-window` each turn.
                Some((marker, window)) => {
                    mailbox.rehydrate_windowed(&blocks, marker, window as usize);
                    let snapshot = mailbox.snapshot();
                    tracing::debug!(
                        "Mailbox windowed-rehydrated (marker {marker}, window {window}): \
                         {} blocks in log → {} messages on the wire for context {context_id}",
                        blocks.len(),
                        snapshot.len(),
                    );
                    snapshot
                }
                None => {
                    let new_blocks = mailbox.catch_up(&blocks);
                    let snapshot = mailbox.snapshot();
                    tracing::debug!(
                        "Mailbox caught up: +{} new blocks, {} messages on the wire for context {}",
                        new_blocks,
                        snapshot.len(),
                        context_id
                    );
                    snapshot
                }
            };
            // If blocks landed after `after_block_id` before hydration ran
            // (e.g. a queued turn, an RC trace/error projection, or a caller
            // that anchored earlier in the log), advance the write point past
            // them so the model's reply lands at the tail rather than above
            // them. Unsent drafts and held drifts stay unseen and after the
            // write point; eligible blocks must already be seen by the mailbox.
            advance_write_point(&blocks, after_block_id, |b| {
                b.status == Status::Draft
                    || b.is_held_drift()
                    || (crate::llm::hydrate::is_history_eligible(b) && !mailbox.has_seen(&b.id))
            });
            Ok(snapshot)
        }
        Err(e) => {
            tracing::error!(
                "Hydration failed for context {}: {} — failing the turn loudly",
                context_id,
                e
            );
            let detail = format!(
                "Could not read conversation history for this context: {e}. \
                 The turn was stopped instead of sending the model an empty session."
            );
            insert_pre_stream_error_block(documents, context_id, after_block_id, &detail);
            Err(())
        }
    }
}

/// The request's tool list: the bound tools this context has loaded
/// (`docs/tools.md`). A context with bound tools and none of them loaded
/// refuses its turn; the `Err` is the refusal.
async fn build_tool_definitions(
    kernel: &Arc<Kernel>,
    context_id: ContextId,
    principal_id: PrincipalId,
) -> Result<Vec<ToolDefinition>, String> {
    // The broker applies bindings and ListTools hooks. A failure refuses the
    // turn so a configuration error cannot silently remove its tools.
    let bound = kernel.list_bound_tools(context_id, principal_id).await.map_err(|e| {
        tracing::error!("Failed to build tool definitions for context {context_id}: {e}");
        format!(
            "Could not resolve this context's tool bindings: {e}. \
             The turn was stopped instead of running the model with no tools."
        )
    })?;
    let blocks = kernel.blocks().block_snapshots(context_id).map_err(|e| {
        format!("Could not read which tools this context has loaded: {e}. The turn was stopped.")
    })?;
    let loaded = crate::mcp::loaded::loaded_set(&blocks);
    let tools: Vec<ToolDefinition> = bound
        .iter()
        .filter(|(_, kt)| loaded.contains(&(kt.instance.clone(), kt.name.clone())))
        .map(|(name, kt)| ToolDefinition {
            name: name.clone(),
            description: kt.description.clone().unwrap_or_default(),
            input_schema: kt.input_schema.clone(),
        })
        .collect();
    if tools.is_empty() && !loaded.is_empty() {
        // Loaded and still granted, but no server answers for the instance.
        let binding = kernel.broker().binding_checked(&context_id).await.map_err(|e| {
            format!("Could not read this context's binding: {e}. The turn was stopped.")
        })?;
        let registered = kernel.broker().instances_snapshot().await;
        let mut absent: Vec<&str> = loaded
            .iter()
            .filter(|(i, t)| binding.allows_tool(i, t) && !registered.contains_key(i))
            .map(|(i, _)| i.as_str())
            .collect();
        absent.dedup();
        if !absent.is_empty() {
            return Err(format!(
                "Every tool this context has loaded is on an instance that is not running ({}), \
                 so the turn did not start rather than run with no tools. `kj mcp list` shows \
                 the instances; the turn can run once one registers.",
                absent.join(", ")
            ));
        }
    }
    if tools.is_empty() && !bound.is_empty() {
        let ctx = context_id.short();
        return Err(format!(
            "This context is bound to {} tools and has none loaded, so the turn did not start. \
             Its senpai or lineage root can list its tools with `kj tool list -c '{ctx}'` and load \
             some with `kj tool load -c '{ctx}' '<name>'`. A context made before tool loading has \
             no loads; rotating it (`kj context rotate '{ctx}'`) runs its rc again once the rc's \
             `kj tool load` lines are fixed (rotate refuses a successor with nothing loaded), or \
             archive it (`kj context archive '{ctx}' --confirm`).",
            bound.len()
        ));
    }
    Ok(tools)
}

/// Rotation signoff surface (`done` from `builtin.turn`), offered even when
/// the context's loadout omits `builtin.turn` (see `docs/contexts.md`).
pub(crate) struct SignoffSurface {
    pub done: ToolDefinition,
    pub server: Arc<dyn crate::mcp::McpServerLike>,
}

/// Build the [`SignoffSurface`] from the registered `builtin.turn` server.
/// `None` only when the kernel registered no such server, which leaves the
/// signoff call with no tools at all.
async fn signoff_surface(
    kernel: &Arc<Kernel>,
    context_id: ContextId,
    tool_ctx: &crate::ExecContext,
) -> Option<SignoffSurface> {
    use crate::mcp::{CallContext, InstanceId};
    let server = kernel
        .broker()
        .instances_snapshot()
        .await
        .into_iter()
        .find(|(instance, _)| *instance == InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE))
        .map(|(_, server)| server)?;
    let ctx = CallContext::new(tool_ctx.principal_id, context_id, tool_ctx.session_id, tool_ctx.kernel_id)
        .with_actor(tool_ctx.actor_id, tool_ctx.reviewer_id);
    let done = server
        .list_tools(&ctx)
        .await
        .ok()?
        .into_iter()
        .find(|tool| tool.name == DONE_TOOL)?;
    Some(SignoffSurface {
        done: ToolDefinition {
            name: done.name,
            description: done.description.unwrap_or_default(),
            input_schema: done.input_schema,
        },
        server,
    })
}

/// Prepare an admitted turn and transfer its existing lease to inference.
/// Startup ownership and cancellation belong to `turn_request::queue_startup`.
pub(super) async fn spawn_admitted_turn(
    kernel: &Arc<Kernel>,
    context_id: ContextId,
    after_block_id: &kaijutsu_types::BlockId,
    tool_ctx: crate::ExecContext,
    user_principal_id: PrincipalId,
    origin: TurnOrigin,
    continuation_epoch: Option<i64>,
    turn_lease: TurnLease,
    context_admission: super::admission::ContextAdmission,
) -> Result<(), String> {
    debug_assert_eq!(context_admission.context(), context_id);
    let documents = kernel.blocks().clone();
    let kernel_arc = kernel.clone();
    let kernel_db = kernel.kernel_db().clone();
    let conversation_cache = kernel.turns().conversations().clone();

    // A startup error is returned, not recorded here: `queue_startup`
    // records every startup failure once (`turn_request::report_failure`).
    let (identity, review) = super::turn_identity::resolve_for_context(&kernel_arc, context_id).await?;
    let performer = {
        let db = kernel_db.lock();
        let character = |principal_id: PrincipalId| -> Result<crate::CharacterIdentity, String> {
            let sheet = db.get_character(principal_id)
                .map_err(|e| format!("Could not read assigned character: {e}"))?
                .ok_or_else(|| format!("Assigned character {principal_id} has no sheet"))?;
            if sheet.retired_at.is_some() {
                return Err(format!("Assigned character {} is retired", sheet.name));
            }
            Ok(crate::CharacterIdentity { principal_id, name: sheet.name })
        };
        character(identity.actor)?
    };
    let reviewer = review.reviewer;
    let tool_ctx = tool_ctx.with_actor(identity.actor, Some(identity.reviewer));

    // Every turn checks the durable quiesce flag before provider work. Refuse
    // unreadable state. Admission already owns a lease; startup failure
    // drops it while retaining the durable seed. Running turns are unaffected.
    let quiesce = {
        let db = kernel_db.lock();
        db.quiesce_state()
    };
    let quiesced = match quiesce {
        Ok(q) => q,
        Err(e) => {
            tracing::error!("quiesce flag read failed: {e}; refusing the turn");
            return Err(format!(
                "cannot read the quiesce flag, so no turn starts: {e}"
            ));
        }
    };
    if let Some(state) = quiesced {
        let reason = match state.reason.as_deref() {
            Some(r) => format!(" Reason: {r}."),
            None => String::new(),
        };
        // Writes land while quiesced, so this explanation reaches the
        // conversation even though the turn does not run.
        let _ = documents
            .insert_block_as(
                context_id,
                None,
                Some(after_block_id),
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Text,
                &format!(
                    "The kernel is quiesced, so no turn starts.{reason} Writes still \
                     land — anything you or anyone else writes is saved and will be \
                     here when turns resume. `kj system status` shows the flag; \
                     `kj system resume` clears it."
                ),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .and_then(|bid| documents.set_ephemeral(context_id, &bid, true));
        return Err(
            "the kernel is quiesced — no turn starts; `kj system resume` clears it".into());
    }

    // Label and state for the situational system-prompt addendum.
    let (ctx_label, ctx_state) = {
        let drift = kernel_arc.drift().read();
        // Guard: block LLM invocation while context is in Staging state
        if let Some(h) = drift.get(context_id)
            && h.state == kaijutsu_types::ContextState::Staging
        {
            // Insert an ephemeral system block explaining why the prompt was rejected
            let _ = documents
                .insert_block_as(
                    context_id,
                    None,
                    Some(after_block_id),
                    kaijutsu_types::Role::System,
                    kaijutsu_types::BlockKind::Text,
                    "Context is in staging mode. Use `kj stage commit` to go live.",
                    kaijutsu_types::Status::Done,
                    kaijutsu_types::ContentType::Plain,
                    Some(PrincipalId::system()),
                )
                .and_then(|bid| documents.set_ephemeral(context_id, &bid, true));
            return Err(
                "context is in staging mode — commit to enable LLM prompts".into());
        }
        match drift.get(context_id) {
            Some(h) => (h.label.clone(), Some(h.state)),
            None => (None, None),
        }
    };

    // The model comes from the context's `model` slot and nowhere else. A
    // context with no `model` slot refuses here, before any provider work.
    let bound = {
        let db = kernel_db.lock();
        if let Some(why) = db.chat_turn_refusal(context_id).map_err(|e| format!("Could not read this context's shadow record: {e}"))? {
            return Err(why);
        }
        crate::model_resolution::context_model(&db, context_id)
            .map_err(|e| format!("Could not read this context's model binding: {e}"))?
            .into_model()?
    };
    let max_output_tokens = bound.max_tokens;
    let context_window = bound.context_window;
    let tunables = bound.tunables.clone();
    let model_name = bound.model.clone();
    let backend_name = bound.backend.clone();
    let (provider, stream_timeouts) = {
        let registry = kernel_arc.llm().read().await;
        match registry.get(&backend_name) {
            Some(p) => {
                let timeouts = StreamTimeouts::resolve(kernel_arc.timeouts(), registry.backend_config(&backend_name));
                (p, timeouts)
            }
            // A bound backend must be registered; no other backend stands in.
            None => {
                let detail = format!(
                    "backend '{backend_name}' for this context is not registered (missing key? \
                     see `kj backend list` / `kj backend show {backend_name}`)"
                );
                tracing::error!("LLM resolution failed for context {context_id}: {detail}");
                return Err(detail);
            }
        }
    };

    let tools = build_tool_definitions(&kernel_arc, context_id, user_principal_id).await?;

    // Assemble the system prompt from the sections this context's rc
    // lifecycle selected, plus per-call facts about its current state and
    // tool inventory. The kernel owns facts, never a mandatory base body.
    //
    // rc sections come from `(Role::System, BlockKind::Text)` blocks in the
    // conversation — typically dropped in by rc-on-create/-on-fork. They
    // land before the `<situation>` addendum.
    let senpai = match crate::llm::system_prompt::senpai_fact(&kernel_db.lock(), context_id) {
        Ok(fact) => fact,
        Err(e) => {
            tracing::error!("senpai fact read failed for context {context_id}: {e}");
            return Err(format!("Could not read this context's performer: {e}. The turn was stopped."));
        }
    };
    let situational = crate::SituationalContext {
        context_id: Some(context_id),
        context_label: ctx_label,
        context_state: ctx_state,
        provider: Some(backend_name.clone()),
        model: Some(model_name.clone()),
        performer: Some(performer.clone()),
        senpai,
    };
    let rc_sections = match crate::read_system_prompt_sections(&documents, context_id) {
        Ok(sections) => sections,
        Err(e) => {
            let detail = format!(
                "Could not read this context's instruction blocks: {e}. The turn was stopped."
            );
            tracing::error!("System prompt read failed for context {context_id}: {e}");
            return Err(detail);
        }
    };
    let system_prompt = crate::build_system_prompt(&situational, &rc_sections);

    tracing::info!(
        "Spawning LLM stream: context={}, model={}",
        context_id,
        model_name
    );

    let after_block_id = *after_block_id;

    // Automatic continuation claims its epoch before starting inference.
    let continuation_epoch = match continuation_epoch {
        Some(epoch) => {
            let window = kernel_arc.gate_resume_window().await?;
            let window_ms = i64::try_from(window.as_millis())
                .map_err(|error| error.to_string())?;
            if !kernel_db.lock().claim_automatic_resume(
                context_id, epoch, kaijutsu_types::now_millis() as i64, window_ms,
            ).map_err(|error| error.to_string())? {
                return Err("automatic continuation window closed before startup".into());
            }
            Some(epoch)
        },
        None => {
            let db = kernel_db.lock();
            Some(db.begin_continuation(context_id, kaijutsu_types::now_millis() as i64)
                .map_err(|error| format!("Could not open continuation window: {error}"))?.epoch)
        },
    };

    assert_eq!(turn_lease.context(), context_id, "turn lease belongs to its request");
    let interrupt = turn_lease.interrupt();

    // The turn's durable record. A turn that cannot be recorded does not run.
    let turn_id = turn_lease.id();
    if let Err(error) = kernel_db.lock().begin_turn(&crate::TurnStart {
        turn_id,
        context_id,
        performer: performer.principal_id,
        role: crate::model_resolution::MODEL.to_string(),
        provider: backend_name,
        model: model_name.clone(),
        started_at: kaijutsu_types::now_millis() as i64,
    }) {
        tracing::error!("turn record for {turn_id} in {context_id} failed: {error}");
        return Err(format!("Could not write the turn record: {error}. The turn was not started."));
    }

    // A newer turn replaces the refusal an open ask was about.
    if let Err(error) = kernel_arc.withdraw_refusal_asks(context_id) {
        tracing::error!(%context_id, %error, "could not withdraw the refused context's ask");
    }

    // Queue admission and this function's return must stay in the same poll.
    // Startup owns refusal; the queued stream owns its terminal event.
    let record_db = kernel_db.clone();
    let accepted = kernel.spawn_runtime_task(move |stop| async move {
        let cancel = interrupt.clone();
        let run = process_llm_stream(
            provider, documents, context_id, model_name, kernel_arc, kernel_db,
            tools, after_block_id, system_prompt, max_output_tokens, context_window, stream_timeouts,
            tunables, conversation_cache, user_principal_id,
            Some(TurnProvenance { performer, reviewer, review_source: review.source }),
            tool_ctx, interrupt, turn_lease, origin,
            continuation_epoch,
        );
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = stop.cancelled() => { cancel.hard(); run.await; }
            _ = &mut run => {}
        }
    });
    if let Err(error) = accepted {
        if let Err(record) = record_db.lock().finish_turn(
            turn_id, kaijutsu_types::now_millis() as i64, "not_started",
        ) {
            tracing::error!("turn record for {turn_id} could not be closed: {record}");
        }
        return Err(error);
    }

    Ok(())
}

/// The two guards on one streaming completion, resolved per backend: the
/// total wall-clock cap and the per-chunk idle limit. A backend's own
/// `request_timeout_secs` / `idle_timeout_secs` (`kj backend set`) win;
/// the kernel-wide `TimeoutPolicy` fills whichever it leaves unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTimeouts {
    pub request: std::time::Duration,
    pub idle: std::time::Duration,
}

impl StreamTimeouts {
    pub fn resolve(
        policy: &kaijutsu_types::TimeoutPolicy,
        backend: Option<&crate::BackendConfig>,
    ) -> Self {
        let secs = |v: Option<u64>, fallback: std::time::Duration| {
            v.map(std::time::Duration::from_secs).unwrap_or(fallback)
        };
        Self {
            request: secs(backend.and_then(|b| b.request_timeout_secs), policy.llm_request_timeout),
            idle: secs(backend.and_then(|b| b.idle_timeout_secs), policy.llm_idle_timeout),
        }
    }

    /// The kernel-wide defaults alone — a caller with no backend in hand.
    pub fn from_policy(policy: &kaijutsu_types::TimeoutPolicy) -> Self {
        Self::resolve(policy, None)
    }
}

/// Classify a stream-start `LlmError` as transient or permanent. Exhaustive
/// over every `LlmError` variant on purpose: a new variant must be
/// classified here before it compiles, rather than silently inheriting
/// whatever the default arm would have done.
fn retry_disposition(error: &LlmError) -> RetryDisposition {
    match error {
        // A malformed request rejects the same messages/opts every time.
        LlmError::InvalidRequest(_) => RetryDisposition::Permanent,
        // A bad or missing credential does not fix itself mid-turn.
        LlmError::AuthError(_) => RetryDisposition::Permanent,
        // A static configuration gap, not a provider outage, so retrying
        // the same missing configuration cannot help.
        LlmError::Unavailable(_) => RetryDisposition::Permanent,
        // The provider is asking us to slow down; the existing backoff is
        // exactly the right response.
        LlmError::RateLimited(_) => RetryDisposition::Transient,
        // Generic provider-side and network failures are ordinarily
        // transient blips worth one more try.
        LlmError::ApiError(_) => RetryDisposition::Transient,
        LlmError::NetworkError(_) => RetryDisposition::Transient,
        LlmError::CompletionError(_) => RetryDisposition::Transient,
        // The same history fills the same window on every attempt.
        LlmError::ContextFull(_) => RetryDisposition::Permanent,
        // The balance does not refill during the backoff.
        LlmError::InsufficientBalance(_) => RetryDisposition::Permanent,
    }
}

/// How long to wait before retry number `attempt` (1-based) of a failed
/// inference. The ceiling doubles from 1 s and stops at 30 s; the wait is
/// that ceiling less up to half of it, chosen by `entropy`, so callers that
/// fail together do not return together.
fn retry_backoff(attempt: u32, entropy: u64) -> std::time::Duration {
    let ceiling_ms = (1000u64 << attempt.saturating_sub(1).min(5)).min(30_000);
    let floor_ms = ceiling_ms / 2;
    let jitter_ms = (u128::from(floor_ms) * u128::from(entropy) / u128::from(u64::MAX)) as u64;
    std::time::Duration::from_millis(floor_ms + jitter_ms)
}

/// Entropy for [`retry_backoff`].
fn backoff_entropy() -> u64 {
    uuid::Uuid::new_v4().as_u128() as u64
}

/// How many times one turn answers an output-ceiling stop with a notice and
/// another inference. Counted over the whole turn, not per run of consecutive
/// stops. The turn then ends with the provider's own `max_tokens` reason.
///
/// Small on purpose: a model that spends the whole ceiling on reasoning tends
/// to do it again, and each continuation costs another ceiling of output
/// tokens. Each continuation also spends an agentic iteration, so the
/// iteration cap still bounds the turn.
const MAX_OUTPUT_CEILING_CONTINUATIONS: u32 = 3;

/// How many times one turn resumes a reply the provider paused inside its
/// own hosted-tool loop (`pause_turn`). Each resume is another inference.
const MAX_PAUSE_CONTINUATIONS: u32 = 5;

/// The tool a context calls to end its task: `builtin.turn`'s `done`.
/// Offering it changes how a turn ends: text with no tool call no longer
/// ends the turn, and a successful `done` ends it after its batch.
pub(crate) const DONE_TOOL: &str = "done";

/// How many times one turn answers a text-only reply with a notice asking for
/// a tool call or `done`, when the context was offered `done`. The next
/// text-only reply ends the turn, so a model that never calls `done` cannot
/// spin.
const MAX_DONE_NUDGES: u32 = 2;

pub(crate) use crate::llm::hydrate::{InstructionForm, SYSTEM_MESSAGES_TOOL, system_messages_result};

/// Kernel instruction form for contexts offered `done`.
pub(crate) const INSTRUCTION_FORM: InstructionForm = InstructionForm::SystemMessagesTool;

/// Advance `anchor` over the blocks that follow it, stopping before the first
/// block for which `stops` is true. A stopped-at block, and everything after
/// it, stays after the write point so `live_tail` still delivers it.
fn advance_write_point(
    blocks: &[kaijutsu_types::BlockSnapshot],
    anchor: &mut kaijutsu_types::BlockId,
    stops: impl Fn(&kaijutsu_types::BlockSnapshot) -> bool,
) {
    let Some(pos) = blocks.iter().position(|b| b.id == *anchor) else {
        return;
    };
    if let Some(last) = blocks[pos + 1..].iter().take_while(|b| !stops(b)).last() {
        *anchor = last.id;
    }
}

/// Advance `anchor` past any non-history-eligible blocks (such as async RC
/// `Trace` blocks) that landed after it mid-turn, stopping before the first
/// unsent draft, held drift, or history-eligible block (like live user input)
/// so `live_tail` still delivers it.
fn advance_past_non_history_blocks(
    documents: &SharedBlockStore,
    context_id: ContextId,
    anchor: &mut kaijutsu_types::BlockId,
) {
    let mut last = None;
    let _ = documents.with_blocks_after(context_id, anchor, |b| {
        if b.status == Status::Draft
            || b.is_held_drift()
            || crate::llm::hydrate::is_history_eligible(b)
        {
            return false;
        }
        last = Some(b.id);
        true
    });
    if let Some(id) = last {
        *anchor = id;
    }
}

/// Record a kernel instruction and deliver it with any input pending after
/// the turn's write point. The block follows that input in the log, so
/// hydration renders them together, in the context's form, as this turn
/// sends them.
#[allow(clippy::too_many_arguments)]
async fn instruct(
    kernel: &Kernel,
    documents: &SharedBlockStore,
    kernel_db: &Arc<parking_lot::Mutex<KernelDb>>,
    media_slots: &crate::model_resolution::TurnMediaSlots,
    context_id: ContextId,
    turn_id: kaijutsu_types::TurnId,
    mailbox: &crate::ConversationMailbox,
    media_cache: &crate::llm::media_cache::MediaBase64Cache,
    messages: &mut Vec<LlmMessage>,
    write_point: &mut kaijutsu_types::BlockId,
    carried: &mut Vec<kaijutsu_types::BlockId>,
    text: &str,
) -> Result<(), StreamFailure> {
    let blocks = documents.block_snapshots(context_id)
        .map_err(|error| StreamFailure::LiveInput(error.to_string()))?;
    let pending = mailbox.live_tail(&blocks, write_point).map_err(StreamFailure::LiveInput)?;
    let after = pending.delivered.last().copied().unwrap_or(*write_point);
    documents.insert_block_as(context_id, None, Some(&after), Role::System, BlockKind::Notification, text,
        Status::Done, ContentType::Plain, Some(PrincipalId::system()))?;
    deliver_live_input(kernel, documents, kernel_db, media_slots, context_id, turn_id, mailbox, media_cache, messages, write_point,
        carried, Delivery::Instruction).await?;
    Ok(())
}

/// What the rotation signoff call tells the model: this turn's last inference,
/// and what it may do in it.
fn rotation_signoff_notice(successor: Option<ContextId>, offers_done: bool) -> String {
    let successor = successor
        .map(|successor| format!("`{}`", successor.to_hex()))
        .unwrap_or_else(|| "its successor".to_string());
    let offer = if offers_done {
        "The only tool is `done`: call it with your signoff, or reply in words."
    } else {
        "No tool is offered: reply in words."
    };
    format!(
        "`kj context rotate` is under way here: {successor} takes over when this turn ends, and this \
         context is then archived with its archive lifecycle. This is your last call. {offer} The \
         turn ends after it either way."
    )
}

/// The file a call writes, when it is a file tool that names one: `edit` or
/// `write` with a `path`, made absolute against the call's cwd. Calls in one
/// batch that write the same file run in call order.
///
/// `tool` is the call's real tool name, not the visible one a qualified
/// binding gives it: the caller resolves `instance__tool` back to `tool`
/// before calling this. `.` path segments are dropped, so `./x.c` and `x.c`
/// key as the one file the model means.
fn written_file(tool: &str, input: &serde_json::Value, cwd: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    if !matches!(tool, "edit" | "write") {
        return None;
    }
    let path = std::path::Path::new(input.get("path")?.as_str()?);
    let joined = match cwd {
        Some(cwd) if path.is_relative() => cwd.join(path),
        _ => path.to_path_buf(),
    };
    Some(normalize_dot_segments(&joined))
}

/// Drop `.` segments so `./a` and `a` name one path, leaving the rest as the
/// model wrote it. A `..` is kept: without resolving it against the real tree
/// we cannot tell `a/../b` from `b`, and two names that differ only in a
/// `..` are rare enough that serializing the wrong pair is cheaper than
/// missing the common `./` one.
fn normalize_dot_segments(path: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        if !matches!(part, std::path::Component::CurDir) {
            out.push(part.as_os_str());
        }
    }
    out
}

/// What the turn knows at an output-ceiling stop, for [`CeilingStop::continues`].
#[derive(Clone, Copy, Debug)]
struct CeilingStop {
    /// The provider stopped this inference at the output ceiling.
    ceiling: bool,
    /// Continuations this turn has already spent.
    continuations_spent: u32,
    /// A beat is waiting on this turn's output.
    timed_delivery: bool,
    cancelled: bool,
    stopping_after_turn: bool,
}

impl CeilingStop {
    /// Whether the turn takes another inference.
    ///
    /// It continues only when the ceiling is what stopped it, the turn has
    /// continuations left, no beat is waiting on it, and no interrupt is
    /// pending. Every other ending is somebody else's to report, and the
    /// caller writes no notice for an inference that will not run — a
    /// durable notice for a response that no longer exists would instruct
    /// the next turn instead.
    fn continues(self) -> bool {
        self.ceiling
            && self.continuations_spent < MAX_OUTPUT_CEILING_CONTINUATIONS
            && !self.timed_delivery
            && !self.cancelled
            && !self.stopping_after_turn
    }
}

#[cfg(test)]
mod ceiling_decision_tests {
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
}

#[cfg(test)]
mod continuation_replay_tests {
    use super::*;
    use crate::llm::{ContentBlock, MessageContent};

    fn signed(text: &str) -> (String, Option<String>) {
        (text.to_string(), Some("signed".to_string()))
    }

    /// A reply of `reasoning` then `text`, replayed as the live turn does.
    fn replayed_assistant(reasoning: Vec<(String, Option<String>)>, text: &str) -> Option<LlmMessage> {
        let mut content: Vec<ContentBlock> = reasoning
            .into_iter()
            .map(|(text, signature)| ContentBlock::Reasoning { text, signature })
            .collect();
        content.push(ContentBlock::Text { text: text.to_string() });
        LlmMessage::assistant_reply(content)
    }

    fn blocks(message: &LlmMessage) -> Vec<&ContentBlock> {
        match &message.content {
            MessageContent::Blocks(blocks) => blocks.iter().collect(),
            MessageContent::Text(_) => Vec::new(),
        }
    }

    /// Text alone replays as the model wrote it.
    #[test]
    fn text_only_replays_as_an_assistant_message() {
        let message = replayed_assistant(Vec::new(), "half a plan")
            .expect("text can stand as an assistant message");
        assert_eq!(message.as_text(), Some("half a plan"));
    }

    /// Signed reasoning rides with the text it belongs to.
    #[test]
    fn signed_reasoning_rides_with_text() {
        let message = replayed_assistant(vec![signed("thinking")], "half a plan")
            .expect("text can stand as an assistant message");
        let blocks = blocks(&message);
        assert!(
            matches!(blocks.first(), Some(ContentBlock::Reasoning { text, .. }) if text == "thinking"),
            "{blocks:?}"
        );
        assert!(
            matches!(blocks.get(1), Some(ContentBlock::Text { text }) if text == "half a plan"),
            "{blocks:?}"
        );
    }

    /// The benchmark's own shape: the ceiling went entirely to reasoning. A
    /// lone Reasoning block is not an assistant turn — the API requires
    /// accompanying text or a tool call, and `llm/hydrate.rs`
    /// (`flush_assistant`) drops the same shape, so replaying it would send
    /// the provider something the next hydration could never reproduce.
    #[test]
    fn reasoning_without_text_replays_nothing() {
        assert!(replayed_assistant(vec![signed("thinking")], "").is_none());
    }

    /// Unsigned reasoning is dropped, so it cannot carry an otherwise empty
    /// message either.
    #[test]
    fn unsigned_reasoning_without_text_replays_nothing() {
        assert!(replayed_assistant(vec![("thinking".into(), None)], "").is_none());
    }

    /// Nothing arrived before the ceiling: no message at all. An assistant
    /// message with empty content is refused by the providers.
    #[test]
    fn an_empty_response_replays_nothing() {
        assert!(replayed_assistant(Vec::new(), "").is_none());
    }

    /// A signed thinking block with no text cannot carry a message without
    /// text.
    #[test]
    fn signed_but_empty_reasoning_replays_nothing() {
        assert!(replayed_assistant(vec![signed("")], "").is_none());
    }

    /// Thinking the API withheld or omitted has no text and a signature the
    /// next request must send back; the text it rides with keeps it.
    #[test]
    fn signed_reasoning_with_no_text_rides_with_the_reply() {
        let message = replayed_assistant(vec![signed("")], "the answer")
            .expect("text can stand as an assistant message");
        let blocks = blocks(&message);
        assert!(
            matches!(blocks.first(), Some(ContentBlock::Reasoning { text, signature })
                if text.is_empty() && signature.as_deref() == Some("signed")),
            "{blocks:?}"
        );
    }

    /// Without a signature there is nothing to verify, so empty reasoning goes.
    #[test]
    fn unsigned_empty_reasoning_is_dropped_from_the_replay() {
        let message = replayed_assistant(vec![("".into(), None)], "the answer")
            .expect("text can stand as an assistant message");
        assert_eq!(message.as_text(), Some("the answer"));
    }

    /// Whitespace is not text: it cannot carry a message either.
    #[test]
    fn whitespace_only_text_replays_nothing() {
        assert!(replayed_assistant(vec![signed("thinking")], "  \n").is_none());
    }
}

#[cfg(test)]
mod stream_timeout_tests {
    use super::*;

    /// A backend's own timeouts win; the policy fills what it leaves unset.
    #[test]
    fn stream_timeouts_take_the_backends_own_values_over_the_policy() {
        use std::time::Duration;
        let policy = kaijutsu_types::TimeoutPolicy::default();
        let none = StreamTimeouts::from_policy(&policy);
        assert_eq!(none.idle, policy.llm_idle_timeout);
        assert_eq!(none.request, policy.llm_request_timeout);
        let mut slow = crate::BackendConfig::new("tenchi", crate::BackendKind::OpenAi);
        slow.idle_timeout_secs = Some(600);
        let t = StreamTimeouts::resolve(&policy, Some(&slow));
        assert_eq!(t.idle, Duration::from_secs(600), "the backend's idle limit");
        assert_eq!(t.request, policy.llm_request_timeout, "request stays the policy's when unset");
        slow.request_timeout_secs = Some(1200);
        let t = StreamTimeouts::resolve(&policy, Some(&slow));
        assert_eq!(t.request, Duration::from_secs(1200));
    }
}

#[cfg(test)]
mod retry_backoff_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_ceiling_doubles_from_one_second_and_stops_at_thirty() {
        let ceilings: Vec<_> = (1..=7).map(|n| retry_backoff(n, 0).max(retry_backoff(n, u64::MAX))).collect();
        let secs: Vec<_> = ceilings.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn jitter_takes_up_to_half_of_the_ceiling() {
        for n in 1..=7 {
            let longest = retry_backoff(n, u64::MAX);
            let shortest = retry_backoff(n, 0);
            assert_eq!(shortest, longest / 2, "attempt {n}");
            let middle = retry_backoff(n, u64::MAX / 2);
            assert!(shortest < middle && middle < longest, "attempt {n}: {middle:?}");
        }
    }

    #[test]
    fn a_huge_attempt_number_does_not_overflow() {
        assert_eq!(retry_backoff(u32::MAX, u64::MAX), Duration::from_secs(30));
    }
}

#[cfg(test)]
mod retry_disposition_tests {
    use super::*;

    /// A bad or missing key will not start working mid-turn: exactly one
    /// attempt, no backoff spent on it.
    #[test]
    fn auth_error_is_permanent() {
        assert_eq!(
            retry_disposition(&LlmError::AuthError("bad key".into())),
            RetryDisposition::Permanent
        );
    }

    /// Retrying an invalid request reproduces the same rejection.
    #[test]
    fn invalid_request_is_permanent() {
        assert_eq!(
            retry_disposition(&LlmError::InvalidRequest("bad shape".into())),
            RetryDisposition::Permanent
        );
    }

    /// `Unavailable` is a static configuration gap, not an outage that heals
    /// on retry.
    #[test]
    fn unavailable_is_permanent() {
        assert_eq!(
            retry_disposition(&LlmError::Unavailable("no provider configured".into())),
            RetryDisposition::Permanent
        );
    }

    /// A network blip is exactly what the bounded backoff exists for.
    #[test]
    fn network_error_is_transient() {
        assert_eq!(
            retry_disposition(&LlmError::NetworkError("connection reset".into())),
            RetryDisposition::Transient
        );
    }

    #[test]
    fn rate_limited_is_transient() {
        assert_eq!(
            retry_disposition(&LlmError::RateLimited("slow down".into())),
            RetryDisposition::Transient
        );
    }

    #[test]
    fn api_error_is_transient() {
        assert_eq!(
            retry_disposition(&LlmError::ApiError("500".into())),
            RetryDisposition::Transient
        );
    }

    #[test]
    fn insufficient_balance_is_permanent() {
        assert_eq!(
            retry_disposition(&LlmError::InsufficientBalance("top up".into())),
            RetryDisposition::Permanent
        );
    }

    #[test]
    fn completion_error_is_transient() {
        assert_eq!(
            retry_disposition(&LlmError::CompletionError("malformed completion".into())),
            RetryDisposition::Transient
        );
    }
}

#[cfg(test)]
mod hydration_tests {
    use super::*;
    use crate::{BlockStoreError, DocumentKind, shared_block_store};

    /// When the block-log read fails during mailbox catch-up, the turn must
    /// fail loudly: a `BlockKind::Error` block lands in the conversation and the
    /// caller gets `Err(())` (so it returns early and never sends the LLM an
    /// empty/partial session). Regression for the silent-fallback that pushed
    /// `LlmMessage::user(content)` onto an empty mailbox snapshot.
    #[test]
    fn hydration_read_failure_surfaces_error_block_and_no_messages() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");

        // Anchor block: the user's just-inserted prompt.
        let mut user_block_id = documents
            .insert_block_as(
                context_id,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::new()),
            )
            .expect("insert user block");

        let mut mailbox = crate::ConversationMailbox::new();

        // Inject a failing read (the real failure mode: DocumentNotFound).
        let read = Err(BlockStoreError::DocumentNotFound(context_id));
        let result = handle_hydration_outcome(
            &documents,
            context_id,
            &mut user_block_id,
            read,
            &mut mailbox,
            None,
        );

        // (b) No messages produced — the caller returns early, so the LLM is
        // never called with an empty message list.
        assert!(
            result.is_err(),
            "hydration failure must fail the turn, not yield a (possibly empty) message list"
        );

        // (a) A visible Error block lands in the conversation.
        let blocks = documents
            .block_snapshots(context_id)
            .expect("read blocks after error insert");
        assert!(
            blocks.iter().any(|b| b.kind == BlockKind::Error),
            "expected a BlockKind::Error block to surface the hydration failure, got: {:?}",
            blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
        );
        // And no model/assistant text block was fabricated.
        assert!(
            !blocks
                .iter()
                .any(|b| b.role == Role::Model && b.kind == BlockKind::Text),
            "no model turn should have been produced on a failed hydration"
        );
    }

    /// A successful read hydrates the mailbox and returns the wire snapshot —
    /// the happy path still works after the refactor.
    #[test]
    fn hydration_read_success_returns_snapshot() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let mut user_block_id = documents
            .insert_block_as(
                context_id,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::new()),
            )
            .expect("insert user block");

        let mut mailbox = crate::ConversationMailbox::new();
        let result =
            hydrate_messages(&documents, context_id, &mut user_block_id, &mut mailbox, None);
        let messages = result.expect("successful hydration");
        assert!(
            !messages.is_empty(),
            "a conversation with a user block must hydrate at least one message"
        );
    }

    /// With a hydration policy `Some((marker, window))`, the turn hydrates only
    /// `[0, marker] ∪ last-window` — the archived middle never reaches the wire.
    /// Pins the windowed branch of the hydrate path end to end (read → window →
    /// snapshot), where a mis-wire (e.g. always passing None) would hide.
    #[test]
    fn windowed_policy_hydrates_prefix_and_tail_skips_middle() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let p = PrincipalId::new();
        let insert = |role, content: &str| {
            documents
                .insert_block_as(
                    context_id,
                    None,
                    None,
                    role,
                    BlockKind::Text,
                    content,
                    Status::Done,
                    ContentType::Plain,
                    Some(p),
                )
                .expect("insert")
        };
        insert(Role::User, "q0");
        let marker = insert(Role::Model, "a0"); // prefix end = [q0, a0]
        insert(Role::User, "q1-ARCHIVED");
        insert(Role::Model, "a1-ARCHIVED");
        insert(Role::User, "q2");
        let mut last = insert(Role::Model, "a2"); // tail (window 2) = [q2, a2]

        let mut mailbox = crate::ConversationMailbox::new();
        let messages =
            hydrate_messages(&documents, context_id, &mut last, &mut mailbox, Some((marker, 2)))
                .expect("windowed hydration");
        let wire: String = messages
            .iter()
            .filter_map(|m| m.as_text().map(str::to_string))
            .collect::<Vec<_>>()
            .join("\n");
        for kept in ["q0", "a0", "q2", "a2"] {
            assert!(wire.contains(kept), "windowed wire must keep {kept}; got: {wire}");
        }
        assert!(
            !wire.contains("ARCHIVED"),
            "the archived middle must not reach the wire; got: {wire}"
        );
    }

    /// RC scripts append `BlockKind::Trace` blocks at the tail of the document.
    /// Hydration must advance `after_block_id` past those trace blocks so the
    /// model's streamed reply lands below them rather than pinning RC messages
    /// at the bottom of the transcript, while still stopping before an unsent
    /// `Status::Draft`.
    #[test]
    fn hydration_advances_after_block_id_past_rc_trace_blocks_but_not_drafts() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let p = PrincipalId::new();
        let user_block = documents
            .insert_block_as(
                context_id,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
                Some(p),
            )
            .expect("insert user block");
        let rc_trace = documents
            .insert_block_as(
                context_id,
                None,
                Some(&user_block),
                Role::System,
                BlockKind::Trace,
                " * S10 coder/prompt/S10-env.kai  [ ok ]",
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .expect("insert rc trace block");
        let _draft = documents
            .insert_block_as(
                context_id,
                None,
                Some(&rc_trace),
                Role::User,
                BlockKind::Text,
                "typing next...",
                Status::Draft,
                ContentType::Plain,
                Some(p),
            )
            .expect("insert draft block");

        let mut anchor = user_block;
        let mut mailbox = crate::ConversationMailbox::new();
        let _ = hydrate_messages(&documents, context_id, &mut anchor, &mut mailbox, None)
            .expect("hydration succeeds");
        assert_eq!(
            anchor, rc_trace,
            "write anchor must advance past RC Trace blocks and stop before Status::Draft"
        );
    }

    /// `[after, Draft, Trace]`: the write point stays before the draft, so a
    /// reply lands before it and the sent draft is delivered by `live_tail`.
    #[test]
    fn hydration_keeps_write_point_before_a_draft_followed_by_a_trace() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let p = PrincipalId::new();
        let user_block = documents
            .insert_block_as(
                context_id, None, None, Role::User, BlockKind::Text, "hello",
                Status::Done, ContentType::Plain, Some(p),
            )
            .expect("insert user block");
        let draft = documents
            .insert_block_as(
                context_id, None, Some(&user_block), Role::User, BlockKind::Text, "typing",
                Status::Draft, ContentType::Plain, Some(p),
            )
            .expect("insert draft");
        let _trace = documents
            .insert_block_as(
                context_id, None, Some(&draft), Role::System, BlockKind::Trace, " * S10 [ ok ]",
                Status::Done, ContentType::Plain, Some(PrincipalId::system()),
            )
            .expect("insert trace");

        let mut anchor = user_block;
        let mut mailbox = crate::ConversationMailbox::new();
        let _ = hydrate_messages(&documents, context_id, &mut anchor, &mut mailbox, None)
            .expect("hydration succeeds");
        assert_eq!(anchor, user_block, "a trace after an unsent draft must not move the write point past it");

        // The draft is sent in place; the live tail now delivers it.
        documents
            .set_status(context_id, &draft, Status::Done)
            .expect("send draft");
        let blocks = documents.block_snapshots(context_id).expect("snapshots");
        let tail = mailbox.live_tail(&blocks, &anchor).expect("live tail");
        assert!(
            tail.delivered.contains(&draft),
            "sent draft must reach live_tail; delivered: {:?}",
            tail.delivered
        );
    }

    /// Traces and other non-history blocks after the anchor are all skipped,
    /// up to the first history-eligible block.
    #[test]
    fn advance_past_non_history_blocks_advances_over_trace_run() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let p = PrincipalId::new();
        let model_block = documents
            .insert_block_as(context_id, None, None, Role::Model, BlockKind::Text, "hi",
                Status::Done, ContentType::Plain, Some(p))
            .expect("model block");
        let t1 = documents
            .insert_block_as(context_id, None, Some(&model_block), Role::System, BlockKind::Trace, "t1",
                Status::Done, ContentType::Plain, Some(PrincipalId::system()))
            .expect("t1");
        let t2 = documents
            .insert_block_as(context_id, None, Some(&t1), Role::System, BlockKind::Trace, "t2",
                Status::Done, ContentType::Plain, Some(PrincipalId::system()))
            .expect("t2");
        documents
            .insert_block_as(context_id, None, Some(&t2), Role::User, BlockKind::Text, "live",
                Status::Done, ContentType::Plain, Some(p))
            .expect("live input");
        let mut anchor = model_block;
        advance_past_non_history_blocks(&documents, context_id, &mut anchor);
        assert_eq!(anchor, t2);
    }

    /// Mid-turn RC `Trace` blocks that append after the turn's current block
    /// must be skipped past before inserting the next streamed block, without
    /// skipping past unseen live user input or anchoring onto an unsent draft.
    #[test]
    fn advance_past_non_history_blocks_skips_mid_turn_traces_without_skipping_live_input() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let p = PrincipalId::new();
        let model_block = documents
            .insert_block_as(
                context_id, None, None, Role::Model, BlockKind::Thinking, "hmm",
                Status::Done, ContentType::Plain, Some(p),
            )
            .expect("insert model block");
        let draft = documents
            .insert_block_as(
                context_id, None, Some(&model_block), Role::User, BlockKind::Text, "wip",
                Status::Draft, ContentType::Plain, Some(p),
            )
            .expect("insert draft");

        // Only a draft after anchor -> anchor stays on model_block.
        let mut anchor = model_block;
        advance_past_non_history_blocks(&documents, context_id, &mut anchor);
        assert_eq!(anchor, model_block, "never anchor onto an unsent draft");

        // RC trace appends after the draft, followed by live user input -> the
        // anchor stays before the draft, so the draft is delivered once sent.
        let rc_trace = documents
            .insert_block_as(
                context_id, None, Some(&draft), Role::System, BlockKind::Trace, " * S10 [ ok ]",
                Status::Done, ContentType::Plain, Some(PrincipalId::system()),
            )
            .expect("insert rc trace");
        let _live_input = documents
            .insert_block_as(
                context_id, None, Some(&rc_trace), Role::User, BlockKind::Text, "wait",
                Status::Done, ContentType::Plain, Some(p),
            )
            .expect("insert live input");

        advance_past_non_history_blocks(&documents, context_id, &mut anchor);
        assert_eq!(
            anchor, model_block,
            "a trace after an unsent draft must not carry the anchor past the draft"
        );

        // Without the draft in the way, traces advance and live input stops.
        let mut anchor = rc_trace;
        advance_past_non_history_blocks(&documents, context_id, &mut anchor);
        assert_eq!(anchor, rc_trace, "stop before live user input");
    }
}

#[cfg(test)]
mod divergence_report_tests {
    use super::*;
    use crate::{DocumentKind, shared_block_store};
    use crate::llm::prefix::Divergence;

    fn conversation() -> (SharedBlockStore, ContextId, kaijutsu_types::BlockId) {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents.create_document(context_id, DocumentKind::Conversation, None).expect("create document");
        let input = documents
            .insert_block_as(context_id, None, None, Role::User, BlockKind::Text, "hello", Status::Done,
                ContentType::Plain, Some(PrincipalId::new()))
            .expect("insert user block");
        (documents, context_id, input)
    }

    /// A request that does not extend the previous one leaves a Trace that
    /// names where it differs, the tokens re-sent, and the thinking dropped.
    #[test]
    fn a_divergence_leaves_a_trace_with_its_cost() {
        let (documents, context_id, input) = conversation();
        let divergence = Divergence { at: Some(11), messages: 40, tokens_after: 8400, thinking_after: 3 };
        report_divergence(&documents, context_id, &input, &divergence, false);
        let blocks = documents.block_snapshots(context_id).unwrap();
        let trace = blocks.iter().find(|b| b.kind == BlockKind::Trace).expect("a Trace block");
        for part in ["message 12 of 40", "8400 tokens", "3 thinking block"] {
            assert!(trace.content.contains(part), "{part}: {}", trace.content);
        }

        let head = Divergence { at: None, messages: 40, tokens_after: 9000, thinking_after: 4 };
        report_divergence(&documents, context_id, &input, &head, false);
        let blocks = documents.block_snapshots(context_id).unwrap();
        assert!(blocks.iter().any(|b| b.kind == BlockKind::Trace && b.content.contains("system prompt or tools")));
    }

    /// A windowed context diverges every turn by design; its cost goes to
    /// the log, not the conversation.
    #[test]
    fn a_windowed_divergence_writes_no_block() {
        let (documents, context_id, input) = conversation();
        let divergence = Divergence { at: Some(3), messages: 20, tokens_after: 900, thinking_after: 0 };
        report_divergence(&documents, context_id, &input, &divergence, true);
        let blocks = documents.block_snapshots(context_id).unwrap();
        assert!(!blocks.iter().any(|b| b.kind == BlockKind::Trace));
    }
}

#[cfg(test)]
mod context_window_warning_tests {
    use super::*;
    use crate::{DocumentKind, shared_block_store};

    /// When the estimated turn size is at/above `CONTEXT_WARNING_THRESHOLD`
    /// of a *known* model window, a visible `BlockKind::Trace` block lands in
    /// the conversation and the turn is never blocked — `warn_if_near_
    /// context_window` returns `()` unconditionally and the already-hydrated
    /// `messages` the caller holds are untouched, so the stream proceeds to
    /// send them regardless of the warning.
    #[test]
    fn over_threshold_with_known_window_inserts_trace_and_does_not_block_turn() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let user_block_id = documents
            .insert_block_as(
                context_id,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::new()),
            )
            .expect("insert user block");

        // ~400 bytes of content -> ~100 estimated tokens (400/4), comfortably
        // over 90% of a 100-token window.
        let messages = vec![LlmMessage::user("x".repeat(400))];
        let window = Some(100u64);

        // The turn's message list is what actually gets sent; prove the
        // warning path doesn't consume or replace it.
        let messages_len_before = messages.len();

        warn_if_near_context_window(
            &documents,
            context_id,
            &user_block_id,
            &messages,
            "anthropic",
            "claude-opus-4-8",
            window,
        );

        assert_eq!(
            messages.len(),
            messages_len_before,
            "the warning path must never mutate the outgoing message list"
        );

        let blocks = documents
            .block_snapshots(context_id)
            .expect("read blocks after warning check");
        let trace = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Trace)
            .unwrap_or_else(|| {
                panic!(
                    "expected a BlockKind::Trace warning block, got kinds: {:?}",
                    blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
                )
            });
        assert!(
            trace.content.contains("claude-opus-4-8"),
            "trace content should name the model: {}",
            trace.content
        );
        assert!(
            trace.content.contains("100-token"),
            "trace content should name the window size: {}",
            trace.content
        );
        assert!(
            trace.content.contains("sent anyway"),
            "trace content should say the turn was sent anyway: {}",
            trace.content
        );
    }

    /// Small conversation, well under the threshold of a known window: no
    /// Trace block appears.
    #[test]
    fn under_threshold_with_known_window_inserts_no_trace() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let user_block_id = documents
            .insert_block_as(
                context_id,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::new()),
            )
            .expect("insert user block");

        let messages = vec![LlmMessage::user("hello")];
        let window = Some(100_000u64);

        warn_if_near_context_window(
            &documents,
            context_id,
            &user_block_id,
            &messages,
            "anthropic",
            "claude-opus-4-8",
            window,
        );

        let blocks = documents
            .block_snapshots(context_id)
            .expect("read blocks after warning check");
        assert!(
            !blocks.iter().any(|b| b.kind == BlockKind::Trace),
            "no warning should fire under threshold; got kinds: {:?}",
            blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
        );
    }

    /// An unknown/unconfigured window (`None`) must never be treated as a
    /// fabricated denominator — no check runs at all, even for a huge
    /// conversation that would clearly be "close to the edge" under any real
    /// window.
    #[test]
    fn unknown_window_inserts_no_trace_even_for_huge_input() {
        let documents = shared_block_store(PrincipalId::new());
        let context_id = ContextId::new();
        documents
            .create_document(context_id, DocumentKind::Conversation, None)
            .expect("create document");
        let user_block_id = documents
            .insert_block_as(
                context_id,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::new()),
            )
            .expect("insert user block");

        let messages = vec![LlmMessage::user("x".repeat(1_000_000))];

        warn_if_near_context_window(
            &documents,
            context_id,
            &user_block_id,
            &messages,
            "anthropic",
            "claude-opus-4-8",
            None,
        );

        let blocks = documents
            .block_snapshots(context_id)
            .expect("read blocks after warning check");
        assert!(
            !blocks.iter().any(|b| b.kind == BlockKind::Trace),
            "an unknown window must never fabricate a denominator; got kinds: {:?}",
            blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
        );
    }
}

/// One tool dispatch, projected into the conversation and its block pair.
///
/// `is_error` tells the model about a refusal; `status` records whether the
/// pair is settled. An unanswered gate leaves the pair `Waiting`.
struct ToolDispatch {
    content: String,
    is_error: bool,
    status: Status,
    /// Error child for a terminal refusal. A pending ask uses only its pair,
    /// which the approval owner can settle in place.
    payload: Option<kaijutsu_types::ErrorPayload>,
    /// Link this ask atomically before publishing the pair as Waiting.
    ask_id: Option<String>,
}

fn map_tool_dispatch_result(
    tool_name: &str,
    result: Result<crate::ExecResult, McpError>,
) -> ToolDispatch {
    match result {
        Ok(r) if r.success => {
            tracing::debug!("Tool {} succeeded: {}", tool_name, r.stdout);
            ToolDispatch {
                content: r.stdout,
                is_error: false,
                status: Status::Done,
                payload: None,
                ask_id: None,
            }
        }
        Ok(r) => {
            // A tool that wrote a body already said what went wrong, and that
            // body is passed through untouched — prefixing "Error: " onto a
            // structured body (the shell envelope, `ShellEnvelope`)
            // makes it unparseable and reports the failure twice. The prefix
            // is for a tool that failed with nothing but stderr to show.
            let content = if r.stdout.is_empty() {
                format!("Error: {}", r.stderr)
            } else {
                r.stdout.clone()
            };
            tracing::warn!("Tool {} failed: {}", tool_name, content);
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Tool,
                severity: kaijutsu_types::ErrorSeverity::Error,
                code: None,
                detail: Some(content.clone()),
                span: None,
                source_kind: Some(kaijutsu_types::BlockKind::ToolResult),
            };
            ToolDispatch {
                content,
                is_error: true,
                status: Status::Error,
                payload: Some(payload),
                ask_id: None,
            }
        }
        // A refusal is a verdict the machinery reached, not an execution
        // failure — "Execution error" below would teach a model that an
        // unanswered ask was a crash, and a retry before the answer lands
        // mints another durable ask. The kind carries a stable code, and
        // `settled_block_status` decides the blocks the same way every
        // shell path does.
        Err(e) if e.as_refusal().is_some() => {
            let status = e.settled_block_status();
            let refusal = e.as_refusal().expect("guarded by the arm above");
            tracing::info!("Tool {} refused: {}", tool_name, refusal);
            let code = match refusal.kind {
                kaijutsu_types::RefusalKind::Denied => "gate.denied",
                kaijutsu_types::RefusalKind::Pending => "gate.pending",
                kaijutsu_types::RefusalKind::GateUnavailable => "gate.unavailable",
                kaijutsu_types::RefusalKind::CapabilityDenied => "capability.denied",
                kaijutsu_types::RefusalKind::FacadeDenied => "capability.facade",
                kaijutsu_types::RefusalKind::LoadoutDenied => "capability.loadout",
            };
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Tool,
                severity: kaijutsu_types::ErrorSeverity::Error,
                code: Some(code.into()),
                detail: Some(refusal.to_string()),
                span: None,
                source_kind: Some(kaijutsu_types::BlockKind::ToolResult),
            };
            // The refusal's own text names the state, the ask and the
            // remedy; a prefix here would restate one of them.
            //
            // `Waiting` withholds the payload rather than authoring it and
            // relying on the two insert sites to skip it: `payload` here is
            // the ONLY input either site reads to decide whether to author a
            // `system/error` child, so deciding once, here, is the whole
            // fix rather than a rule two call sites must both remember.
            let payload = (status != Status::Waiting).then_some(payload);
            ToolDispatch {
                content: refusal.to_string(),
                is_error: true,
                status,
                payload,
                ask_id: refusal.ask_id().map(str::to_owned),
            }
        }
        Err(McpError::Policy(PolicyError::Timeout { timeout_ms, .. })) => {
            tracing::error!(
                "Tool {} timed out after {}ms (per-instance policy call_timeout)",
                tool_name,
                timeout_ms
            );
            let secs = timeout_ms as f64 / 1000.0;
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Tool,
                severity: kaijutsu_types::ErrorSeverity::Error,
                code: Some("tool.timeout".into()),
                detail: Some(format!("Tool '{}' timed out after {:.1}s", tool_name, secs)),
                span: None,
                source_kind: Some(kaijutsu_types::BlockKind::ToolResult),
            };
            ToolDispatch {
                content: format!("Error: tool '{}' timed out after {:.1}s", tool_name, secs),
                is_error: true,
                status: Status::Error,
                payload: Some(payload),
                ask_id: None,
            }
        }
        Err(e) => {
            tracing::error!("Tool {} execution error: {}", tool_name, e);
            let payload = kaijutsu_types::ErrorPayload {
                category: kaijutsu_types::ErrorCategory::Tool,
                severity: kaijutsu_types::ErrorSeverity::Error,
                code: None,
                detail: Some(e.to_string()),
                span: None,
                source_kind: Some(kaijutsu_types::BlockKind::ToolResult),
            };
            ToolDispatch {
                content: format!("Execution error: {}", e),
                is_error: true,
                status: Status::Error,
                payload: Some(payload),
                ask_id: None,
            }
        }
    }
}

/// Dispatch one tool call through the broker and map the outcome for the
/// conversation.
///
/// The broker enforces the instance's live `call_timeout` policy and races
/// it against cancellation. A hard interrupt wins when both are ready.
async fn dispatch_and_map_tool_result(
    kernel: &Arc<Kernel>,
    tool_name: &str,
    params: &str,
    tool_ctx: &crate::ExecContext,
    cancel: tokio_util::sync::CancellationToken,
) -> ToolDispatch {
    let result = kernel
        .dispatch_tool_via_broker_with_cancel(tool_name, params, tool_ctx, cancel)
        .await;
    map_tool_dispatch_result(tool_name, result)
}

fn pending_shell_operation_receipt(
    kernel: &Arc<Kernel>,
    documents: &SharedBlockStore,
    context_id: ContextId,
    tool_ctx: &crate::ExecContext,
    source: &str,
    ask_id: &str,
) -> Result<String, String> {
    if let Some(existing) = kernel.shell_operations().get_by_ask(ask_id, context_id)? {
        return Ok(existing.receipt.operation_id);
    }
    let arguments: serde_json::Value = serde_json::from_str(source).map_err(|error| error.to_string())?;
    let command_source = arguments.get("command").and_then(serde_json::Value::as_str)
        .ok_or_else(|| "pending shell call has no command".to_string())?;
    let receipt = documents.start_shell_operation(crate::shell_operations::ShellOperationStart {
            notify: false,
        context: context_id, principal: tool_ctx.principal_id, actor: tool_ctx.actor_id,
        source: command_source, tool: "shell", input: serde_json::json!({"command": command_source}),
        kind: kaijutsu_types::ToolKind::Shell, role: Role::Model, excluded: true, status: Status::Waiting,
        ask: Some((ask_id, crate::PairOwner::Turn)),
    }).map_err(|error| error.to_string())?;
    Ok(receipt.operation_id)
}

/// Whether a shell call asked to run in the background. A missing key
/// defaults to `false`, matching `ShellParams`'s own default.
fn runs_in_background(params: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(params).ok()
        .and_then(|value| value.get("run_in_background").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

fn make_pending_shell_receipt(
    kernel: &Arc<Kernel>, documents: &SharedBlockStore, context_id: ContextId,
    tool_ctx: &crate::ExecContext, tool_name: &str, params: &str,
    ask_id: Option<&str>, content: &mut String, is_error: &mut bool, status: &mut Status,
) {
    if !matches!(tool_name, "shell" | "shell_readonly") || *status != Status::Waiting {
        return;
    }
    let Some(ask_id) = ask_id else { return; };
    // Read the model's raw call arguments, not a parsed `ShellParams` — this
    // helper only sees the JSON the model actually sent. A missing key
    // defaults to `false`, matching `ShellParams`'s own default: an omitted
    // `run_in_background` waits for completion, so it must not mint a
    // background receipt any more than an explicit `run_in_background: false`
    // would.
    if !runs_in_background(params) {
        return;
    }
    match pending_shell_operation_receipt(kernel, documents, context_id, tool_ctx, params, ask_id) {
        Ok(operation_id) => {
            let mut receipt = ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Waiting);
            receipt.stderr = format!("operation {operation_id} is waiting for ask {ask_id}; the command has not run");
            receipt.operation_id = Some(operation_id);
            receipt.ask_id = Some(ask_id.to_owned());
            *content = receipt.to_value().to_string();
            *is_error = false;
            *status = Status::Done;
        }
        Err(error) => {
            *content = format!("Could not create receipt for pending ask {ask_id}: {error}");
            *is_error = true;
            *status = Status::Error;
        }
    }
}

/// A tool call the provider sent, recorded as a durable call block and
/// waiting for its answer. `unparsed` holds the error result for a call
/// whose arguments did not parse; such a call never dispatches.
struct PendingCall {
    id: String,
    name: String,
    input: serde_json::Value,
    call: kaijutsu_types::BlockId,
    unparsed: Option<String>,
}

/// What the model reads back for one tool call.
struct ToolAnswer {
    content: String,
    is_error: bool,
}

/// Settle the placed answer of a call whose arguments did not parse with its
/// error, the way a dispatched call's result is settled.
fn answer_unparsed_call(
    documents: &SharedBlockStore, context_id: ContextId,
    call: kaijutsu_types::BlockId, answer: kaijutsu_types::BlockId, detail: String,
) -> crate::block_store::BlockStoreResult<(ToolAnswer, kaijutsu_types::BlockId)> {
    documents.settle_tool_result_as(context_id, &call, &answer, &detail, Default::default(),
        Status::Error, true, PrincipalId::system(), None, None)?;
    Ok((ToolAnswer { content: detail, is_error: true }, answer))
}

/// Settle a rotation signoff call the surface did not offer. The signoff call
/// offers `done` and nothing else, so a sibling the model names anyway is
/// refused here, before the loadout sees it: an archived context's tool call
/// would fail later with a protocol error about a context that is leaving.
fn answer_unoffered_signoff_call(
    documents: &SharedBlockStore, context_id: ContextId,
    call: kaijutsu_types::BlockId, answer: kaijutsu_types::BlockId, tool: &str,
) -> crate::block_store::BlockStoreResult<(ToolAnswer, kaijutsu_types::BlockId)> {
    let detail = format!(
        "`{tool}` is not offered in this call: a rotation signoff offers only `done`. \
         Call `done` with your signoff, or reply in words; the turn ends after this call."
    );
    documents.settle_tool_result_as(context_id, &call, &answer, &detail, Default::default(),
        Status::Error, true, PrincipalId::system(), None, None)?;
    Ok((ToolAnswer { content: detail, is_error: true }, answer))
}

/// Answer a rotation signoff's `done` from the `builtin.turn` server itself,
/// never through the context's binding.
///
/// The signoff surface is the rotation's, not the loadout's: `*` does not cover
/// `builtin.turn`, so a seat whose rc never opted in would have `done` refused
/// by the binding. Going to the registered server also keeps a loadout's own
/// `done` (a collision, or a stale grant) from intercepting the report. The
/// result is an ordinary durable call/result pair, as a bound `done` call's is,
/// and the turn loop reads the verdict from the call's arguments either way.
#[allow(clippy::too_many_arguments)]
async fn answer_signoff_done(
    documents: &SharedBlockStore, context_id: ContextId,
    server: &Arc<dyn crate::mcp::McpServerLike>,
    tool_name: &str, input: &serde_json::Value, tool_ctx: &crate::ExecContext,
    cancel: tokio_util::sync::CancellationToken,
    call: kaijutsu_types::BlockId, result: kaijutsu_types::BlockId,
) -> crate::block_store::BlockStoreResult<(ToolAnswer, kaijutsu_types::BlockId)> {
    use crate::mcp::{CallContext, InstanceId, KernelCallParams, ToolContent};
    debug_assert_eq!(tool_name, DONE_TOOL, "only `done` skips the binding for a signoff");
    let mut ctx = CallContext::new(
        tool_ctx.principal_id, context_id, tool_ctx.session_id, tool_ctx.kernel_id,
    )
    .with_actor(tool_ctx.actor_id, tool_ctx.reviewer_id);
    ctx.publishes_pair = true;
    ctx.tool_call = Some(call);
    let params = KernelCallParams {
        instance: InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE),
        tool: DONE_TOOL.to_string(),
        arguments: input.clone(),
    };
    let (text, is_error) = match server.call_tool(params, &ctx, cancel).await {
        Ok(answer) => {
            let text = answer.content.iter().map(|content| match content {
                ToolContent::Text(text) => text.clone(),
                ToolContent::Json(value) => value.to_string(),
            }).collect::<String>();
            (text, answer.is_error)
        }
        Err(error) => (format!("done: {error}"), true),
    };
    let status = if is_error { Status::Error } else { Status::Done };
    documents.settle_tool_result_as(context_id, &call, &result, &text, Default::default(),
        status, is_error, PrincipalId::system(), None, None)?;
    Ok((ToolAnswer { content: text, is_error }, result))
}

/// Place a model call's Running result after `after`. A batch places every
/// result, in call order, after the inference's last block before any call
/// runs, so the log holds the calls and then their answers, as the next request sends
/// them, and hydration rebuilds that request exactly.
fn place_running_result(
    documents: &SharedBlockStore, context_id: ContextId, call: kaijutsu_types::BlockId,
    after: kaijutsu_types::BlockId, tool_use_id: &str, turn_lease: &TurnLease,
) -> crate::block_store::BlockStoreResult<kaijutsu_types::BlockId> {
    let result = documents.insert_tool_result_as(context_id, &call, Some(&after), "", Status::Running,
        None, Some(TypesToolKind::Builtin), Some(PrincipalId::system()), Some(tool_use_id.to_owned()))?;
    turn_lease.track_block(result);
    Ok(result)
}

/// Execute a recorded model call only after its Running result exists
/// (`place_running_result`).
async fn dispatch_recorded_tool_result(
    documents: &SharedBlockStore, context_id: ContextId, kernel: &Arc<Kernel>,
    tool_name: &str, input: &serde_json::Value, tool_ctx: &crate::ExecContext,
    cancel: tokio_util::sync::CancellationToken, interrupt: &ContextInterruptState,
    call: kaijutsu_types::BlockId, result: kaijutsu_types::BlockId,
) -> crate::block_store::BlockStoreResult<(ToolAnswer, kaijutsu_types::BlockId)> {
    tokio::task::yield_now().await;

    let mut tool_ctx = tool_ctx.clone();
    tool_ctx.publishes_pair = true;
    tool_ctx.tool_call = Some(call);
    let tool_ctx = &tool_ctx;
    let params = input.to_string();
    loop {
        let ToolDispatch { mut content, mut is_error, status: mut settled_status, payload, ask_id } =
            dispatch_and_map_tool_result(kernel, tool_name, &params, tool_ctx, cancel.clone()).await;
        let refusal = kernel.held_asks().refusal();
        // A background call holds only until its answer: the worker releases
        // it when the approved command starts, and the result is a running
        // receipt, or the denial. Hold before the receipt publishes the
        // operation's `Waiting` pair.
        // The shell tool answers a gated background call with a waiting receipt
        // and has already published the operation, so an answer can race the
        // hold: the worker checks for a holder under the lock it claims with, so
        // a hold registered after that claim finds the ask redeemed instead.
        let background = matches!(tool_name, "shell" | "shell_readonly") && runs_in_background(&params);
        let waiting_background = background.then(|| ShellEnvelope::from_tool_result(&content)).flatten()
            .filter(|env| env.status == kaijutsu_types::shell_envelope::ShellStatus::Waiting)
            .and_then(|env| env.ask_id)
            .or_else(|| ask_id.clone().filter(|_| background && settled_status == Status::Waiting));
        let background_hold = waiting_background.map(|ask| {
            let hold = refusal.is_none().then(|| kernel.held_asks().hold(&ask, super::held_asks::HoldUntil::Started));
            let claimed = kernel.kernel_db().lock().ask_redeemed(&ask).unwrap_or_else(|error| {
                tracing::error!(%ask, %error, "could not read whether a background ask was claimed; waiting on it");
                false
            });
            (ask, hold.filter(|_| !claimed))
        });
        make_pending_shell_receipt(kernel, documents, context_id, tool_ctx, tool_name, &params,
            ask_id.as_deref(), &mut content, &mut is_error, &mut settled_status);
        if let Some((ask, hold)) = background_hold {
            let reason = match hold {
                Some(mut hold) => {
                    let released = hold.wait(&interrupt.stop_waiting).await;
                    if !released && interrupt.keeps_held_asks() {
                        // The ask stays pending, so the waiting receipt
                        // is this call's answer.
                        hold.leave_to_worker();
                        None
                    } else {
                        drop(hold);
                        Some((!released).then_some(INTERRUPTED_HOLD))
                    }
                }
                // Refused, or already claimed by the worker (no reason).
                None => Some(refusal),
            };
            if let Some(reason) = reason {
                (content, is_error) = background_answer(kernel, documents, context_id, &ask, reason);
            }
        }

        // People read the clean output; the model reads it rendered with the facts
        // that change its next step (`ShellEnvelope::model_text`). Those facts
        // already say how a shell call failed, so only a non-shell error result
        // also carries the Error child's payload. The result stores the rendered
        // text only when it differs from the output, and keeps the shell envelope
        // (output blank) as its record; hydration replays what the model read.
        // Project the actual output once so both readers get clean text.
        let envelope = ShellEnvelope::from_tool_result(&content);
        let source = envelope.as_ref().map_or_else(|| content.clone(), |env| env.readable_output());
        let ansi = crate::ansi_ingest::project(source.as_bytes());
        let block_content = ansi.as_ref().map_or(source.as_str(), |projection| projection.text.as_str());
        let mut model_content = match &envelope {
            Some(env) => env.model_text(block_content),
            None => block_content.to_owned(),
        };
        if let (Some(payload), None) = (&payload, &envelope) {
            model_content.push_str("\n\n");
            model_content.push_str(&kaijutsu_types::format_error_payload_for_llm(payload, &payload.summary_line()));
        }
        let record = envelope.map(|env| env.with_clean_output("").to_value().to_string());
        let styles = ansi.as_ref().map(|projection| (projection.spans.clone(), source.as_bytes()));
        // A call left waiting on its ask holds this turn until the answer is
        // settled. Hold before publishing `Waiting`: the worker acts only on a
        // published pair, and it must find the holder when it does.
        let hold = match (&ask_id, settled_status, refusal) {
            (Some(ask), Status::Waiting, None) => Some(kernel.held_asks().hold(ask, super::held_asks::HoldUntil::Settled)),
            _ => None,
        };
        documents.settle_tool_result_as(context_id, &call, &result, block_content,
            crate::block_store::ModelRecord {
                model_content: (model_content != block_content).then_some(model_content.as_str()),
                envelope: record.as_deref(),
                only_for_model_call: false,
            },
            settled_status, is_error, PrincipalId::system(), styles, ask_id.as_deref())?;
        if ask_id.is_some() { crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows()); }
        if let (Some(mut hold), Some(ask)) = (hold, ask_id.as_deref()) {
            let settled = hold.wait(&interrupt.stop_waiting).await;
            if !settled && interrupt.keeps_held_asks() {
                // The ask stays pending and the pair `Waiting`: an allow
                // runs the stored command in the approval worker, which
                // settles this result in place.
                hold.leave_to_worker();
                return Ok((held_result(documents, context_id, &result, ask, HoldEnd::Kept), result));
            }
            drop(hold);
            if !settled {
                end_hold(kernel, context_id, call, result, ask, INTERRUPTED_HOLD);
                return Ok((held_result(documents, context_id, &result, ask, HoldEnd::Interrupted), result));
            }
            // An ask with no stored command: the call itself is the delivery.
            // An allow makes it again, and its redemption spends the answer.
            match super::approval_resume::answer_without_command(kernel, ask) {
                Some(Ok(())) => continue,
                Some(Err(denial)) => {
                    documents.settle_tool_result_as(context_id, &call, &result, &denial, Default::default(),
                        Status::Error, true, PrincipalId::system(), None, None)?;
                    return Ok((ToolAnswer { content: denial, is_error: true }, result));
                }
                None => return Ok((held_result(documents, context_id, &result, ask, HoldEnd::Settled), result)),
            }
        }
        if let (Some(ask), Status::Waiting, Some(reason)) = (ask_id.as_deref(), settled_status, refusal) {
            end_hold(kernel, context_id, call, result, ask, reason);
            return Ok((held_result(documents, context_id, &result, ask, HoldEnd::Interrupted), result));
        }
        let anchor = if let Some(payload) = payload {
            documents.insert_error_block_as(context_id, &result, &payload, payload.summary_line(), Some(PrincipalId::system()))?
        } else { result };
        return Ok((ToolAnswer { content: model_content, is_error }, anchor));
    }
}

const INTERRUPTED_HOLD: &str = "The turn was interrupted while waiting for this approval; nothing ran.";

/// Stop holding on `ask`, or never start, for `reason`. An unanswered ask is
/// abandoned and an unrun answer spent, and the pair settles as an error
/// carrying `reason`. An answer the worker already claimed stays the
/// worker's: dropping the hold stops its command, and it settles the pair.
fn end_hold(kernel: &Arc<Kernel>, context_id: ContextId, call: kaijutsu_types::BlockId,
    result: kaijutsu_types::BlockId, ask: &str, reason: &str) {
    let ended = kernel.kernel_db().lock().end_held_ask(ask, reason);
    match ended {
        Ok(crate::kernel_db::HeldAskEnd::Claimed) => {}
        Ok(_) => {
            let mut outcome = super::command_outcome::CommandOutcome::new(super::command_outcome::CommandExecution::NotRun, 0);
            outcome.settlement_error = Some(reason.to_owned());
            if let Err(error) = super::command::settle_outcome(kernel, context_id, &call, &result, &outcome, None) {
                tracing::error!(%ask, %error, "could not settle an interrupted hold's pair");
            }
            crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        }
        Err(error) => tracing::error!(%ask, %error, "could not end an interrupted hold's ask"),
    }
}

/// What a background call that held on `ask` returns: a running receipt once
/// the approved command started, or its operation's settled error (the
/// denial, or why it did not run). A `reason` ends the hold first, as
/// [`end_hold`] does for a foreground call.
fn background_answer(kernel: &Arc<Kernel>, documents: &SharedBlockStore, context_id: ContextId,
    ask: &str, reason: Option<&str>) -> (String, bool) {
    let operation = match kernel.shell_operations().get_by_ask(ask, context_id) {
        Ok(Some(operation)) => operation,
        result => return (format!("The operation waiting on ask {ask} could not be read ({result:?})."), true),
    };
    let receipt = operation.receipt;
    if let Some(reason) = reason {
        end_hold(kernel, context_id, receipt.command_block_id, receipt.output_block_id, ask, reason);
    }
    let output = documents.get_block_snapshot(context_id, &receipt.output_block_id).ok().flatten();
    match output {
        Some(block) if block.status == Status::Error => {
            (crate::llm::hydrate::model_tool_result_text(&block, &block.content), true)
        }
        _ => {
            let mut running = ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Running);
            running.operation_id = Some(receipt.operation_id);
            running.ask_id = Some(ask.to_owned());
            (running.to_value().to_string(), false)
        }
    }
}

/// How a held call stopped holding, for [`held_result`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldEnd {
    /// The approval worker released the hold.
    Settled,
    /// The turn stopped waiting and ended the hold.
    Interrupted,
    /// The turn stopped waiting and left the ask pending for the approval
    /// worker; the result block is still `Waiting`.
    Kept,
}

/// What a held call returns to the model: its result block, read the way
/// hydration reads it, so a later hydration replays what was sent. The
/// block is settled, or still `Waiting` when the ask was kept.
fn held_result(documents: &SharedBlockStore, context_id: ContextId, result: &kaijutsu_types::BlockId,
    ask: &str, end: HoldEnd) -> ToolAnswer {
    match documents.get_block_snapshot(context_id, result).ok().flatten() {
        Some(block) if matches!(block.status, Status::Done | Status::Error)
            || (end == HoldEnd::Kept && block.status == Status::Waiting) => {
            let stdout = (block.content_type == kaijutsu_types::ContentType::Diff && !block.content.is_empty())
                .then(|| crate::llm::hydrate::project_diff_for_hydration(&block.content));
            let content = crate::llm::hydrate::model_tool_result_text(&block, stdout.as_deref().unwrap_or(&block.content));
            ToolAnswer { content, is_error: block.is_error }
        }
        _ => ToolAnswer {
            content: match end {
                HoldEnd::Settled => format!("The approval worker released ask {ask} without settling this result; inspect block {}.", result.to_key()),
                HoldEnd::Interrupted => format!("The turn was interrupted while waiting for ask {ask}."),
                HoldEnd::Kept => format!("The turn was interrupted while ask {ask} stays pending; inspect block {}.", result.to_key()),
            },
            is_error: true,
        },
    }
}

/// Records `llm.turn` span usage once at turn exit using the final call's snapshot
/// (each call resends the growing history, so summing would multiply-count).
#[must_use = "the record happens when the guard drops"]
struct TurnUsageOnSpan {
    span: tracing::Span,
    last: Option<TurnUsage>,
    /// Streams the provider cut for lack of capacity this turn. A cut sends
    /// no usage, so this is the only count of those attempts.
    cuts: u32,
}

struct TurnUsage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    stop_reason: Option<String>,
}

impl Drop for TurnUsageOnSpan {
    fn drop(&mut self) {
        if self.cuts > 0 {
            self.span.record("llm.stream_cuts", u64::from(self.cuts));
        }
        let Some(usage) = self.last.take() else {
            return;
        };
        self.span.record("llm.usage.input_tokens", usage.input_tokens);
        self.span.record("llm.usage.output_tokens", usage.output_tokens);
        self.span.record("llm.usage.cache_read_tokens", usage.cache_read_tokens);
        self.span.record("llm.usage.cache_write_tokens", usage.cache_write_tokens);
        self.span.record("llm.usage.reasoning_tokens", usage.reasoning_tokens);
        if let Some(stop_reason) = usage.stop_reason {
            self.span.record("llm.response.stop_reason", stop_reason.as_str());
        }
    }
}

/// Adds one provider call's spend to the turn's `turns` row (`turn_id`; `None`
/// for a call no row records) and to the meter, and returns its raw counts.
/// The row sums every call's raw counts: each call is spend. A call that
/// reported no counts spent nothing we know of and leaves the row as it is.
/// A turn's inferences and a one-shot prompt both record through here.
pub(crate) fn record_turn_spend(
    kernel_db: &parking_lot::Mutex<KernelDb>,
    turn_id: Option<kaijutsu_types::TurnId>,
    provider_name: &str,
    model_name: &str,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    extra: &Option<crate::llm::UsageExtra>,
) -> crate::kernel_db::KernelDbResult<crate::RawUsage> {
    // DeepSeek reports an automatic-cache hit/miss split and reasoning
    // tokens; Anthropic reports cache read/creation. Absent extra means zeros.
    let raw = raw_usage(input_tokens, output_tokens, extra);
    if let Some(turn_id) = turn_id
        && !(input_tokens.is_none() && output_tokens.is_none())
    {
        kernel_db.lock().add_turn_usage(turn_id, raw)?;
    }
    // Hosted tool calls bill per call, which tokens cannot price.
    if let Some(turn_id) = turn_id
        && let Some(uses) = extra.as_ref().map(crate::llm::UsageExtra::hosted_tool_uses).filter(|uses| !uses.is_empty())
    {
        kernel_db.lock().add_turn_tool_uses(turn_id, &uses)?;
    }
    // The global meter (no-op until OTel is enabled). Both the completed and
    // cancelled paths spend tokens, so record before branching.
    // cache_creation maps from the provider extra (Anthropic cache writes);
    // reasoning rides as its own gen_ai.token.type.
    kaijutsu_telemetry::record_llm_usage(
        provider_name,
        model_name,
        kaijutsu_telemetry::TokenCounts {
            input: input_tokens.unwrap_or(0),
            output: output_tokens.unwrap_or(0),
            cache_read: raw.cache_read,
            cache_creation: raw.cache_write,
            reasoning: raw.reasoning,
        },
    );
    Ok(raw)
}

/// The turn outcome a completed call's stop reason reports: the output
/// limit is `MaxTokens`; refusal, stop sequence, and every other reason are
/// `EndTurn` until the public stop-reason type distinguishes them.
pub(crate) fn turn_stop_reason(stop_reason: Option<&str>) -> TurnStopReason {
    match stop_reason {
        Some("max_tokens") | Some("length") => TurnStopReason::MaxTokens,
        _ => TurnStopReason::EndTurn,
    }
}

/// Records one provider call's spend: the turn's row, the turn span, the
/// meter, and the context's fill gauge. A `Done` and an `Error` that carries
/// usage both come here, because a call that failed after the provider
/// reported its counts still spent them.
#[allow(clippy::too_many_arguments)]
fn record_call_usage(
    kernel_db: &parking_lot::Mutex<KernelDb>,
    records_turn: bool,
    turn_id: kaijutsu_types::TurnId,
    context_id: ContextId,
    provider_name: &str,
    model_name: &str,
    cache_breakpoints: &[crate::llm::stream::CacheTarget],
    usage_on_span: &mut TurnUsageOnSpan,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    extra: &Option<crate::llm::UsageExtra>,
    stop_reason: &Option<String>,
) -> Result<(), StreamFailure> {
        use crate::llm::UsageExtra;
        // A write that fails fails the turn.
        let raw = record_turn_spend(
            kernel_db, records_turn.then_some(turn_id), provider_name, model_name,
            input_tokens, output_tokens, extra,
        ).map_err(|error| StreamFailure::TurnRecord(error.to_string()))?;
        let (cache_read, cache_write, reasoning) = (raw.cache_read, raw.cache_write, raw.reasoning);

        // The turn span gets this call's usage at turn exit, once
        // (`TurnUsageOnSpan`); a later call replaces it.
        usage_on_span.last = Some(TurnUsage {
            input_tokens: input_tokens.unwrap_or(0),
            output_tokens: output_tokens.unwrap_or(0),
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            reasoning_tokens: reasoning,
            stop_reason: stop_reason.clone(),
        });


        // Context-usage gauge: snapshot of the latest call (input includes cache_read/write for
        // Claude since Anthropic excludes them from input_tokens; OpenAI-compat already includes them).
        // Skip upsert when both counts are `None` so an interrupted stream before usage arrives
        // doesn't clobber the previous snapshot with zeros.
        if input_tokens.is_none() && output_tokens.is_none() {
            tracing::debug!(
                "context usage not recorded for {context_id}: provider \
                 reported no token counts (stream ended before usage \
                 arrived); keeping the previous snapshot"
            );
        } else {
            let is_claude = matches!(extra, Some(UsageExtra::Claude(_)));
            let total_input_tokens = input_tokens.unwrap_or(0)
                + if is_claude { cache_read + cache_write } else { 0 };
            // Only Claude turns `cache_breakpoints` into wire `cache_control`.
            let cache_ttl_secs = if is_claude {
                longest_cache_ttl_secs(cache_breakpoints)
            } else {
                0
            };
            let usage_row = crate::ContextUsageRow {
                context_id,
                provider: provider_name.to_string(),
                model: model_name.to_string(),
                input_tokens: total_input_tokens as i64,
                output_tokens: output_tokens.unwrap_or(0) as i64,
                cache_read_tokens: cache_read as i64,
                cache_write_tokens: cache_write as i64,
                reasoning_tokens: reasoning as i64,
                cache_ttl_secs,
                updated_at: kaijutsu_types::now_millis() as i64,
            };
            if let Err(e) = kernel_db.lock().set_context_usage(&usage_row) {
                // Non-fatal: the turn itself succeeded; only the
                // usage gauge failed to persist. Loud log (not
                // silent) so a persistently-failing write is
                // observable, but the conversation must not fail
                // because a telemetry-adjacent counter didn't write.
                tracing::warn!(
                    "Failed to persist context usage for {context_id}: {e}"
                );
            }
        }
    Ok(())
}

/// Process LLM streaming and tool calls until completion or interrupt.
/// `after_block_id` anchors ordering; `TurnUsageOnSpan` records final usage at turn exit.
#[derive(Debug, Clone)]
struct TurnProvenance {
    performer: crate::CharacterIdentity,
    reviewer: crate::CharacterIdentity,
    review_source: crate::approval_identity::ReviewSource,
}

// The full turn context (provider, target block, interrupt/cache/kernel
// handles) has to reach the stream loop somehow; a params struct would just
// relocate these 17 fields without changing the shape of the problem.
fn record_continuation_yield(
    kernel_db: &parking_lot::Mutex<KernelDb>,
    context_id: ContextId,
    continuation_epoch: Option<i64>,
) {
    let Some(epoch) = continuation_epoch else {
        return;
    };
    if let Err(error) = kernel_db
        .lock()
        .record_continuation_yield(context_id, epoch, kaijutsu_types::now_millis() as i64)
    {
        tracing::error!(
            "Could not record continuation yield for {context_id} epoch {epoch}: {error}"
        );
    }
}

#[tracing::instrument(
    name = "llm.turn",
    skip_all,
    fields(
        llm.provider = provider.name(),
        llm.model = %model_name,
        context.id = %context_id,
        principal.id = %user_principal_id,
        actor.id = tracing::field::Empty,
        reviewer.id = tracing::field::Empty,
        review.source = tracing::field::Empty,
        actor.name = tracing::field::Empty,
        reviewer.name = tracing::field::Empty,
        llm.usage.input_tokens = tracing::field::Empty,
        llm.usage.output_tokens = tracing::field::Empty,
        llm.usage.cache_read_tokens = tracing::field::Empty,
        llm.usage.cache_write_tokens = tracing::field::Empty,
        llm.usage.reasoning_tokens = tracing::field::Empty,
        llm.response.stop_reason = tracing::field::Empty,
        llm.stream_cuts = tracing::field::Empty,
        turn.id = %turn_lease.id(),
        turn.stop_reason = tracing::field::Empty,
        turn.origin = tracing::field::Empty,
    )
)]
#[allow(clippy::too_many_arguments)]
async fn process_llm_stream(
    provider: Arc<Provider>,
    documents: SharedBlockStore,
    context_id: ContextId,
    model_name: String,
    kernel: Arc<Kernel>,
    kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    tools: Vec<ToolDefinition>,
    after_block_id: kaijutsu_types::BlockId,
    system_prompt: String,
    max_output_tokens: Option<u64>,
    // The binding's context window; `None` shows as unknown.
    context_window: Option<u64>,
    // This backend's total and idle guards (`StreamTimeouts::resolve`).
    stream_timeouts: StreamTimeouts,
    // The binding slot's optional parameters. An unset one is omitted from
    // the request.
    tunables: SlotTunables,
    conversation_cache: Arc<ConversationCache>,
    // The requester authors the TurnFlow outcome event; provider blocks
    // use the performing character carried by tool_ctx.
    user_principal_id: PrincipalId,
    // Resolved once when the turn begins. Tool calls receive IDs in their
    // CallContext, but character names belong on the turn span only: no
    // per-tool character database reads.
    provenance: Option<TurnProvenance>,
    tool_ctx: crate::ExecContext,
    interrupt: Arc<ContextInterruptState>,
    turn_lease: TurnLease,
    // Who asked for the turn (see `spawn_llm_for_prompt`). Rides onto every
    // terminal `TurnFlow` this stream publishes; the publish itself is
    // unconditional. It fires at actual stream end with the real output block
    // id, not at spawn racing the model.
    origin: TurnOrigin,
    continuation_epoch: Option<i64>,
) {
    let turn_id = turn_lease.id();
    let records_turn = provenance.is_some();
    let panic_anchor = after_block_id.clone();
    // The mailbox lock keeps conversation exclusion through terminal publication.
    // The lease releases liveness first so observers see that this turn ended.
    // A queued cancellation does not need to acquire the mailbox lock.
    let session = conversation_cache.get_or_create(context_id);
    let mut mailbox = tokio::select! {
        biased;
        _ = interrupt.cancel.cancelled() => None,
        mailbox = session.lock() => Some(mailbox),
    };
    // Input that arrives while this turn runs joins it (`deliver_live_input`).
    // Input it accepted but never delivered is handled by its wake after the
    // turn, unless this turn was stopped: stopping a turn also stops the
    // input it accepted.
    let mut undelivered = Vec::new();
    let outcome = if let Some(mailbox) = mailbox.as_mut() {
        kernel.turns().open_ingress_at(context_id, turn_id, turn_lease.interrupt(), Some(after_block_id));
        // Boxed so the turn's state lives on the heap: an unoptimized build
        // sizes this frame by every local, and a 2 MB thread has little to
        // spare. `a_turn_future_stays_small` pins the size.
        let outcome = std::panic::AssertUnwindSafe(Box::pin(run_llm_stream(
            provider, documents.clone(), context_id, model_name, kernel.clone(), kernel_db.clone(),
            tools, after_block_id, system_prompt, max_output_tokens, context_window, stream_timeouts, tunables,
            conversation_cache, user_principal_id, provenance, tool_ctx, interrupt, origin,
            continuation_epoch, &mut *mailbox, &turn_lease,
        ))).catch_unwind().await;
        let pending = kernel.turns().close_ingress(context_id, turn_id);
        let stopped = turn_lease.interrupt().cancel.is_cancelled()
            || turn_lease.interrupt().stop_after_turn.load(std::sync::atomic::Ordering::Relaxed);
        if outcome.is_ok() && !stopped {
            undelivered = pending.into_iter().filter(|input| !mailbox.has_seen(&input.block)).collect();
        }
        outcome
    } else {
        Ok(Ok(TurnFlow::Completed {
            turn_id, context_id, principal_id: user_principal_id, output_block_id: None,
            reason: TurnStopReason::Cancelled { immediate: true }, origin,
        }))
    };
    let mut stream_failure = false;
    let outcome = outcome.map(|result| result.unwrap_or_else(|error| {
        stream_failure = true;
        turn_lease.interrupt().hard();
        TurnFlow::Failed { turn_id, context_id, principal_id: user_principal_id,
            error: error.to_string(), origin }
    }));

    if outcome.is_err() { turn_lease.interrupt().hard(); }
    let (cleanup, mut cleanup_panic) = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| turn_lease.settle_blocks(&documents))) {
        Ok(result) => (result, None),
        Err(panic) => (Err("block cleanup panicked; the document may require recovery".into()), Some(panic)),
    };
    let can_record_diagnostic = cleanup.is_ok();
    record_continuation_yield(&kernel_db, context_id, continuation_epoch);
    match outcome {
        Ok(mut event) => {
            let refused = turn_lease.refused();
            let cleanup_error = match cleanup {
                Err(error) => Some(format!("Model turn block cleanup failed: {error}")),
                Ok(count) if count > 0 && matches!(event, TurnFlow::Completed { reason, .. } if reason.output_is_complete()) =>
                    Some(format!("Model turn ended with {count} unfinished block(s); they were marked Error.")),
                _ => None,
            };
            let mut needs_diagnostic = stream_failure || cleanup_error.is_some();
            if let Some(mut error) = cleanup_error {
                if let TurnFlow::Failed { error: original, .. } = &event {
                    error = format!("{original}; {error}");
                }
                tracing::error!(%context_id, %error);
                event = TurnFlow::Failed { turn_id, context_id, principal_id: user_principal_id, error, origin };
            }
            // Close the turn's record with how it ended. A write that fails
            // turns the ending into a failure that says so.
            let mut record_failed = false;
            if records_turn && let Some(mut error) = finish_turn_record(&kernel_db, &event, refused) {
                record_failed = true;
                if let TurnFlow::Failed { error: original, .. } = &event {
                    error = format!("{original}; {error}");
                }
                tracing::error!(%context_id, %error);
                event = TurnFlow::Failed { turn_id, context_id, principal_id: user_principal_id, error, origin };
                needs_diagnostic = true;
            }
            // The ask opens once the turn's record says `refused`: an answer
            // lifts the hold of that record, so it must exist first.
            if refused && records_turn && !record_failed && matches!(event, TurnFlow::Failed { .. }) {
                match kernel.open_refusal_ask(context_id, turn_id) {
                    Ok(_) => {}
                    Err(error) => tracing::error!(%context_id, %error, "could not open the ask for a refused context"),
                }
            }
            // Do not re-enter a document whose cleanup failed. Terminal
            // publication remains possible when its journal is unavailable.
            if needs_diagnostic && can_record_diagnostic {
                let TurnFlow::Failed { error, .. } = &event else { unreachable!("write and cleanup faults fail the turn") };
                if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                    insert_pre_stream_error_block(&documents, context_id, &panic_anchor, error))) {
                    tracing::error!(%context_id, "recording the turn diagnostic panicked");
                    cleanup_panic = Some(panic);
                }
            }
            // A turn stopped before it held the conversation still leaves its
            // notice when no other turn holds it.
            let idle = if mailbox.is_none() { session.try_lock() } else { None };
            if can_record_diagnostic && let Some(mailbox) = mailbox.as_deref().or(idle.as_deref()) {
                record_turn_end(&documents, context_id, &panic_anchor, mailbox, &event, refused);
            }
            drop(idle);
            // A rotation this turn deferred settles here, after the turn's own
            // end: its `done` verb is admitted while the predecessor is still
            // live, and the archive follows. A signoff report runs the verb
            // even in a turn a person prompted (`DoneInfo::from_signoff`).
            let rotation = turn_lease.take_rotation();
            let ending = match (rotation.is_some(), turn_lease.take_done()) {
                (true, Some(report)) => crate::rc::DoneInfo::from_signoff(&event, report),
                (_, report) => crate::rc::DoneInfo::from_ending(&event, origin, report, turn_lease.refused()),
            };
            turn_lease.finish(&event).await;
            kernel.turn_flows().publish(event);
            if let Some(ending) = ending {
                super::rc_lifecycle::fire_done(&kernel, context_id, panic_anchor, ending).await;
            }
            if let Some((rotation, _settled)) = rotation {
                settle_rotation(&kernel, rotation).await;
            }
            if let Some(panic) = wake_undelivered_input(&kernel, &documents, context_id, undelivered).await {
                cleanup_panic.get_or_insert(panic);
            }
            if let Some(panic) = cleanup_panic { std::panic::resume_unwind(panic); }
        }
        Err(panic) => {
            let mut error = "Model turn panicked; execution stopped and side effects may be incomplete.".to_string();
            if let Err(cleanup_error) = cleanup { error.push_str(&format!(" Block cleanup failed: {cleanup_error}")); }
            if can_record_diagnostic && std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                insert_pre_stream_error_block(&documents, context_id, &panic_anchor, &error))).is_err() {
                tracing::error!(%context_id, "recording the panic diagnostic also panicked");
            }
            let event = TurnFlow::Failed {
                turn_id, context_id, principal_id: user_principal_id, error: error.into(), origin,
            };
            if records_turn && let Some(record) = finish_turn_record(&kernel_db, &event, false) {
                tracing::error!(%context_id, "{record}");
            }
            if can_record_diagnostic && let Some(mailbox) = mailbox.as_deref()
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                    record_turn_end(&documents, context_id, &panic_anchor, mailbox, &event, false))).is_err() {
                tracing::error!(%context_id, "recording the turn-end notice after a panic also panicked");
            }
            // A turn that panicked still settles the rotation it deferred: the
            // successor exists and its caller asked for the rotation, so
            // leaving the predecessor live serves nobody. The settled outcome
            // is written into the predecessor's log.
            let rotation = turn_lease.take_rotation();
            turn_lease.finish(&event).await;
            kernel.turn_flows().publish(event);
            if let Some((rotation, _settled)) = rotation {
                settle_rotation(&kernel, rotation).await;
            }
            std::panic::resume_unwind(panic);
        }
    }
}

/// Settle the rotation this turn deferred to its end: run the predecessor's
/// `archive` lifecycle, then commit — archive it and hand its label, ring
/// seat, and handoff pointer to the successor.
///
/// The turn's outcome is already published, so there is no caller left to
/// return to: the dispatcher writes the outcome as a kernel notice in the
/// predecessor's log (which archive keeps), and a failure leaves the
/// predecessor live with the successor unlabeled for inspection, as a
/// rotation that stops before its commit does. The turn still holds the
/// context's conversation lock, so no new turn starts on the predecessor
/// while this runs. It runs after `fire_done`, which admits the `done` verb
/// while the predecessor is still live.
async fn settle_rotation(kernel: &Arc<Kernel>, rotation: crate::runtime::turn_state::PendingRotation) {
    let (predecessor, successor) = (rotation.predecessor, rotation.successor);
    let Some(dispatcher) = kernel.broker().kj_dispatcher().await else {
        tracing::error!(
            %predecessor, %successor,
            "no kj dispatcher is wired; the deferred rotation cannot settle, so the predecessor stays live and the successor is unlabeled"
        );
        return;
    };
    match dispatcher.settle_rotation(rotation).await {
        Ok(message) => tracing::info!(%predecessor, %successor, "the deferred rotation settled: {message}"),
        Err(error) => tracing::error!(
            %predecessor, %successor,
            "the deferred rotation did not settle: {error}"
        ),
    }
}

/// Close the turn's `turns` row with how `event` ended it. Returns the
/// message of a failed write, for the caller to turn into the turn's failure.
fn finish_turn_record(kernel_db: &parking_lot::Mutex<KernelDb>, event: &TurnFlow, refused: bool) -> Option<String> {
    let (turn_id, stop_reason) = match event {
        TurnFlow::Completed { turn_id, reason, .. } => (*turn_id, reason.as_str()),
        TurnFlow::Failed { turn_id, .. } if refused => (*turn_id, "refused"),
        TurnFlow::Failed { turn_id, .. } => (*turn_id, "failed"),
        _ => unreachable!("only terminal events close a turn"),
    };
    kernel_db.lock()
        .finish_turn(turn_id, kaijutsu_types::now_millis() as i64, stop_reason)
        .err()
        .map(|error| format!("Could not write the turn record: {error}"))
}

/// A refusal repeats for the same request, so the turn that met one stops.
/// Its error block stays in the log for people and leaves the model's
/// history, and the context's continuation closes to automatic resume. A
/// drive or wake is held separately, by [`Kernel::refusal_hold`], which reads
/// the turn's `refused` stop reason until a person's prompt starts a newer
/// turn. A write fault is logged; the turn already ended.
fn settle_refusal(
    documents: &SharedBlockStore,
    kernel_db: &parking_lot::Mutex<KernelDb>,
    context_id: ContextId,
    error_block: &kaijutsu_types::BlockId,
) {
    if let Err(error) = documents.set_ephemeral(context_id, error_block, true) {
        tracing::error!(%context_id, %error, "could not keep the refusal's error block out of the model's history");
    }
    if let Err(error) = kernel_db.lock().record_continuation_interrupt(
        context_id, PrincipalId::system(), kaijutsu_types::now_millis() as i64)
    {
        tracing::error!(%context_id, %error, "could not close the continuation after a refusal");
    }
}

/// The notice a turn that ended without a complete reply leaves for the
/// next one, or `None` for a turn that finished. It is short, says no reply
/// was given, and asks the model not to pick the turn up unprompted. After a
/// refusal ([`settle_refusal`]) it says only that the provider declined the
/// request and that the next message carries on from the last result.
fn turn_end_notice(event: &TurnFlow, refused: bool) -> Option<String> {
    const TAIL: &str = "It gave no complete reply; do not resume it unless asked.";
    if refused && matches!(event, TurnFlow::Failed { .. }) {
        return Some("[The previous request got no reply because the provider declined it. Continue from the last result.]".into());
    }
    match event {
        TurnFlow::Completed { reason: TurnStopReason::Cancelled { .. }, .. } =>
            Some(format!("[The previous turn was interrupted before it finished. {TAIL}]")),
        TurnFlow::Failed { error, .. } => {
            let line = error.lines().next().unwrap_or_default().trim().trim_end_matches('.');
            let reason: String = line.chars().take(200).collect();
            let cut = if reason.len() < line.len() { "..." } else { "" };
            Some(format!("[The previous turn failed before it finished: {reason}{cut}. {TAIL}]"))
        }
        _ => None,
    }
}

/// Record, as a kernel instruction, that the turn ended without a complete
/// reply. It lands after the turn's own blocks and before the first user
/// block after `start` that the model never read, so the next turn reads the
/// prompt, any partial reply, this notice, then the new input. A write fault
/// is logged: the turn already ended, and its error block still says why.
fn record_turn_end(
    documents: &SharedBlockStore,
    context_id: ContextId,
    start: &kaijutsu_types::BlockId,
    mailbox: &crate::llm::ConversationMailbox,
    event: &TurnFlow,
    refused: bool,
) {
    let Some(notice) = turn_end_notice(event, refused) else { return };
    let anchor = documents.block_snapshots(context_id).map(|blocks| {
        let from = blocks.iter().position(|b| b.id == *start).map_or(0, |i| i + 1);
        let cut = blocks[from..].iter().position(|b| b.role == Role::User && !mailbox.has_seen(&b.id))
            .map_or(blocks.len(), |i| from + i);
        blocks[..cut].last().map(|b| b.id)
    });
    let written = match anchor {
        Ok(after) => documents.insert_block_as(context_id, None, after.as_ref(), Role::System,
            BlockKind::Notification, &notice, Status::Done, ContentType::Plain, Some(PrincipalId::system())),
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        tracing::error!(%context_id, %error, "could not record that the turn ended without a reply");
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_llm_stream(
    provider: Arc<Provider>,
    documents: SharedBlockStore,
    context_id: ContextId,
    model_name: String,
    kernel: Arc<Kernel>,
    kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    tools: Vec<ToolDefinition>,
    mut after_block_id: kaijutsu_types::BlockId,
    system_prompt: String,
    max_output_tokens: Option<u64>,
    // The binding's context window; `None` shows as unknown.
    context_window: Option<u64>,
    // This backend's total and idle guards (`StreamTimeouts::resolve`).
    stream_timeouts: StreamTimeouts,
    // The binding slot's optional parameters. An unset one is omitted from
    // the request.
    tunables: SlotTunables,
    conversation_cache: Arc<ConversationCache>,
    // The requester authors the TurnFlow outcome event; provider blocks
    // use the performing character carried by tool_ctx.
    user_principal_id: PrincipalId,
    // Resolved once when the turn begins. Tool calls receive IDs in their
    // CallContext, but character names belong on the turn span only: no
    // per-tool character database reads.
    provenance: Option<TurnProvenance>,
    tool_ctx: crate::ExecContext,
    interrupt: Arc<ContextInterruptState>,
    // Who asked for the turn (see `spawn_llm_for_prompt`). Rides onto every
    // terminal `TurnFlow` this stream publishes; the publish itself is
    // unconditional. It fires at actual stream end with the real output block
    // id, not at spawn racing the model.
    origin: TurnOrigin,
    continuation_epoch: Option<i64>,
    mailbox: &mut crate::ConversationMailbox,
    turn_lease: &TurnLease,
) -> Result<TurnFlow, StreamFailure> {
    let turn_id = turn_lease.id();
    // A turn started by `spawn_admitted_turn` has a `turns` row; the
    // calls it makes are added to it.
    let records_turn = provenance.is_some();
    if let Some(identity) = provenance {
        let span = tracing::Span::current();
        span.record("actor.id", tracing::field::display(identity.performer.principal_id));
        span.record("reviewer.id", tracing::field::display(identity.reviewer.principal_id));
        span.record("review.source", identity.review_source.as_str());
        span.record("actor.name", identity.performer.name.as_str());
        span.record("reviewer.name", identity.reviewer.name.as_str());
    }

    // Records the final call's usage on the `llm.turn` span when this
    // function exits, whichever path it takes.
    let mut usage_on_span = TurnUsageOnSpan {
        span: tracing::Span::current(),
        last: None,
        cuts: 0,
    };

    // Provider-output blocks stamp `actor_principal`; kernel-authored blocks stamp `PrincipalId::system()`.
    let actor_principal = tool_ctx.actor_id;

    // Fail loudly on hydration-policy read error so a windowed context cannot silently hydrate full history.
    let hydration_policy = match kernel_db.lock().get_hydration_policy(context_id) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(
                "Hydration policy read failed for context {context_id}: {e}; failing the turn"
            );
            return Ok(TurnFlow::Failed {
                turn_id, context_id,
                principal_id: user_principal_id,
                error: format!("hydration policy unreadable: {e}"),
                origin,
            });
        }
    };
    // A context offered `get_system_messages` reads kernel instructions and
    // drift arrivals through it.
    mailbox.set_instruction_form(if tools.iter().any(|tool| tool.name == SYSTEM_MESSAGES_TOOL) {
        InstructionForm::SystemMessagesTool
    } else {
        InstructionForm::SystemText
    });
    let mut messages = match hydrate_messages(
        &documents,
        context_id,
        &mut after_block_id,
        mailbox,
        hydration_policy,
    ) {
        Ok(messages) => messages,
        // Hydration failed and surfaced a visible Error block; fail the turn
        // loudly rather than streaming against an empty/partial session. This is a
        // terminal path: return Failed for the finalization owner to publish.
        Err(()) => {
            return Ok(TurnFlow::Failed {
                turn_id, context_id,
                principal_id: user_principal_id,
                error: "hydration failed: could not read conversation history".to_string(),
                origin,
            });
        }
    };
    // Holding the mailbox lock serializes turns per context; `messages` is a local working copy.
    // Media slots (`docs/contexts.md`): matching -> native bytes, other -> shadow/marker, absent -> marker.
    let media_slots = match crate::model_resolution::turn_media_slots(&kernel_db.lock(), context_id) {
        Ok(mut slots) => {
            if slots.turn_model.is_none() {
                slots.turn_backend = Some(provider.name().to_string());
                slots.turn_model = Some(model_name.clone());
            }
            slots
        }
        Err(e) => {
            tracing::warn!(%context_id, "failed to read media slots, treating as unset: {e}");
            crate::model_resolution::TurnMediaSlots {
                turn_backend: Some(provider.name().to_string()),
                turn_model: Some(model_name.clone()),
                image: None,
                audio: None,
                video: None,
            }
        }
    };
    {
        let cas: std::sync::Arc<dyn crate::ContentStore> = kernel.cas().clone();
        crate::llm::resolve_turn_media(
            &mut messages,
            cas,
            Some(conversation_cache.media_cache()),
            &kernel_db,
            &documents,
            &media_slots,
        )
        .await;
    }

    // Pre-flight context-size warning (warn-and-send, after CAS media resolution).
    {
        warn_if_near_context_window(
            &documents,
            context_id,
            &after_block_id,
            &messages,
            provider.name(),
            &model_name,
            context_window,
        );
    }

    // Name what this turn costs when it does not extend the last request: a
    // hydration that applied an exclusion or an edit, or a sliding window.
    let sent_prefix = crate::llm::prefix::SentPrefix::of(Some(&system_prompt), &tools, &messages);
    if let Some(divergence) = mailbox.last_sent().and_then(|last| last.divergence(&sent_prefix, &messages)) {
        report_divergence(&documents, context_id, &after_block_id, &divergence, hydration_policy.is_some());
    }

    tracing::debug!(
        "Sending {} messages for context {}",
        messages.len(),
        context_id
    );

    // Counts model calls this turn: the step number on request logs. A
    // mid-stream retry keeps its call's number.
    let mut iteration: u32 = 0;
    // Requests sent for the current step, across startup and mid-stream
    // retries: the attempt number on request logs.
    let mut step_attempt: u32 = 0;
    // When the current step's total wall-clock cap ends. Fixed when the step's
    // first stream opens, so its mid-stream retries share it.
    let mut step_deadline: Option<tokio::time::Instant> = None;
    // The loop is re-entering the same step after a mid-stream cut.
    let mut resending = false;
    // Request sensors: the summary line always, the body dump when
    // `KJ_LLM_REQUEST_DUMP` names a directory. One trace per turn, so a write
    // failure warns once.
    let request_trace = crate::llm::request_dump::RequestTrace::new(
        context_id, turn_id, 0, crate::llm::request_dump::dump_dir_from_env(),
    );
    // Output-ceiling continuations spent by this turn, against
    // `MAX_OUTPUT_CEILING_CONTINUATIONS`.
    let mut ceiling_continuations: u32 = 0;
    let mut pause_continuations: u32 = 0;
    let mut done_nudges: u32 = 0;
    // Max retries for transient LLM provider failures (network blips, rate limits)
    const MAX_LLM_RETRIES: u32 = 2;
    // Transient mid-stream cuts sent again so far, against `MAX_LLM_RETRIES`.
    let mut stream_retries: u32 = 0;

    // Track last inserted block for ordering - each new block goes after the previous
    let mut last_block_id = after_block_id;
    // Exact final model text for the turn event and any admitted score handoff.
    // A tool-only turn has no text output; consumers must not substitute the tail.
    let mut output_block_id: Option<kaijutsu_types::BlockId> = None;
    // Structured stop reason for `TurnFlow::Completed`; every loop `break` sets this.
    let mut stop_reason_out = TurnStopReason::EndTurn;
    // Input blocks carried into the next request, settled after that inference completes.
    let mut carried_input: Vec<kaijutsu_types::BlockId> = Vec::new();
    let mut signoff: Option<SignoffSurface> = None;
    let mut signoff_call = false;

    // Hosted calls this turn made, by provider id, for their results: a
    // reply paused inside the provider's loop gets its result in the next.
    let mut hosted_calls: std::collections::HashMap<String, kaijutsu_types::BlockId> = std::collections::HashMap::new();
    // A paused reply, last in `messages` while its continuation streams; the
    // continuation joins it, so the turn holds one reply as hydration does.
    let mut paused_reply: Vec<ContentBlock> = Vec::new();
    'agentic: loop {
        if interrupt.cancel.is_cancelled() {
            stop_reason_out = TurnStopReason::Cancelled { immediate: true };
            break;
        }
        if resending {
            resending = false;
        } else {
            iteration += 1;
            step_attempt = 0;
            step_deadline = None;
        }

        // What this inference offers: the turn's surface, or `done` alone for
        // the rotation signoff. `offers_done` also decides whether a call in
        // the batch is the `done` that ends the turn.
        let offered: &[ToolDefinition] = if signoff_call {
            signoff.as_ref().map(|surface| std::slice::from_ref(&surface.done)).unwrap_or_default()
        } else {
            &tools
        };
        let offers_done = offered.iter().any(|tool| tool.name == DONE_TOOL);
        // Whether a text-only reply leaves the task open: in an autonomous
        // turn, or in any turn on a headless kernel, nobody answers it.
        let runs_to_done = offers_done
            && (origin == TurnOrigin::Autonomous || kernel.mode() == crate::KernelMode::Headless);

        // Soft interrupt: stop before the next LLM call. The in-flight model
        // call already finished, so the output block is a whole phrase — that
        // is the difference `immediate: false` records.
        if interrupt
            .stop_after_turn
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            tracing::info!(
                "Soft interrupt requested for {}, stopping agentic loop",
                context_id
            );
            stop_reason_out = TurnStopReason::Cancelled { immediate: false };
            break;
        }

        tracing::debug!(
            "Agentic loop iteration {} with {} messages, {} tools",
            iteration,
            messages.len(),
            tools.len()
        );

        // Build shared-knob options. Provider-specific knobs (Claude
        // extended thinking, Gemini grounding) live as typed builder
        // methods on the provider's native request — applied inside
        // its `Client::stream()` based on configuration and context
        // state. The cache_breakpoints carrier is the one exception:
        // it's a Claude-specific policy populated per-context by rc
        // lifecycle scripts via `kj cache` (see
        // `project_cache_breakpoint_policy`). A DB read failure here
        // is non-fatal — we log and proceed without caching, since
        // prompt caching is an optimization, not a correctness
        // requirement.
        let cache_breakpoints: Vec<CacheTarget> = {
            let db = kernel_db.lock();
            match db.list_cache_breakpoints(context_id) {
                Ok(bps) => bps,
                Err(e) => {
                    tracing::warn!(
                        "Failed to read cache breakpoints for {context_id}: {e} — proceeding without caching"
                    );
                    Vec::new()
                }
            }
        };

        // The control list is the other per-context carrier, with the
        // opposite failure rule: a list that cannot be read, or a row that does
        // not decode, fails the turn. Sending the turn without the list would
        // change what the model does and say nothing. The refusal is built
        // here and raised in the request loop below as a permanent
        // `InvalidRequest`, so it is not sent again and lands as an error
        // block like any other refusal.
        let (controls, controls_refusal) = match kernel_db.lock().list_context_controls(context_id) {
            Ok(controls) => (controls, None),
            Err(e) => (Vec::new(), Some(format!("Could not read the control list of this context: {e}"))),
        };

        let is_council_provider = matches!(provider.as_ref(), Provider::Council(_));
        let (ride_vibe, live_council, _council_hud_guard) = if is_council_provider {
            let ride = match crate::kj::gate_policy::load_config(kernel.vfs(), &kernel_db).await {
                Ok(cfg) => {
                    let db = kernel_db.lock();
                    let perf = crate::kj::gate_policy::performer_of(&db, Some(context_id)).ok().flatten();
                    crate::kj::gate_policy::guardian_for_context(&db, &cfg, context_id, perf.as_ref())
                        .ok()
                        .flatten()
                        .map_or(true, |g| g.vibe)
                }
                Err(_) => true,
            };
            let stats = Arc::new(crate::llm::stream::LiveCouncilStats::default());
            let guard = kernel.hud().begin_council_stream(context_id, stats.clone());
            (ride, Some(stats), Some(guard))
        } else {
            (false, None, None)
        };

        let mut build_opts = apply_tunables(
            BuildOpts::with_output_limit(&model_name, max_output_tokens)
                .with_system(&system_prompt)
                .with_tools(offered.to_vec())
                .with_cache_breakpoints(cache_breakpoints)
                .with_controls(controls)
                .with_vfs(kernel.vfs().clone())
                .with_ride_vibe(ride_vibe),
            &tunables,
        );
        if let Some(stats) = live_council {
            build_opts = build_opts.with_live_council(stats);
        }

        // `retry_disposition` decides which startup failures keep the
        // bounded backoff and which are permanent refusals that stop after
        // one attempt. A mid-stream error is sent again only when the
        // provider marked it transient and the attempt wrote no block; see
        // the `StreamEvent::Error` arm below.
        let mut stream = {
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                step_attempt += 1;
                // A refused control list records no inference request.
                let stamp = continuation_epoch.filter(|_| controls_refusal.is_none()).map(|epoch| kernel_db.lock().admit_inference_request(
                    context_id, epoch, kaijutsu_types::now_millis() as i64,
                )).transpose();
                let started = match stamp {
                    Ok(_) if controls_refusal.is_some() => Err(LlmError::InvalidRequest(
                        controls_refusal.clone().unwrap_or_default(),
                    )),
                    Ok(Some(false)) => Err(LlmError::InvalidRequest(
                        "The continuation closed after performer reassignment; this inference request was not started.".into()
                    )),
                    Ok(_) => tokio::select! {
                        biased;
                        _ = interrupt.cancel.cancelled() => {
                            stop_reason_out = TurnStopReason::Cancelled { immediate: true };
                            break 'agentic;
                        }
                        result = provider.stream(
                            build_opts.clone().with_trace(request_trace.at_step(iteration).at_attempt(step_attempt)),
                            messages.clone(),
                        ) => result,
                    },
                    Err(error) => Err(LlmError::InvalidRequest(format!(
                        "Could not record inference request: {error}"
                    ))),
                };
                match started {
                    Ok(s) => {
                        mailbox.record_sent(crate::llm::prefix::SentPrefix::of(Some(&system_prompt), offered, &messages));
                        if attempt > 1 {
                            tracing::debug!("LLM stream started on attempt {}", attempt);
                        } else {
                            tracing::debug!("LLM stream started successfully");
                        }
                        break s;
                    }
                    Err(e) if attempt <= MAX_LLM_RETRIES
                        && !signoff_call
                        && retry_disposition(&e) == RetryDisposition::Transient => {
                        let delay = retry_backoff(attempt, backoff_entropy());
                        tracing::warn!(
                            "LLM stream failed (attempt {}/{}): {}, retrying in {:?}",
                            attempt,
                            MAX_LLM_RETRIES + 1,
                            e,
                            delay
                        );
                        tokio::select! {
                            biased;
                            _ = interrupt.cancel.cancelled() => {
                                stop_reason_out = TurnStopReason::Cancelled { immediate: true };
                                break 'agentic;
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "Failed to start LLM stream after {} attempts: {}",
                            attempt,
                            e
                        );
                        let (category, code) = e.category_and_code();
                        let payload = kaijutsu_types::ErrorPayload {
                            category,
                            severity: kaijutsu_types::ErrorSeverity::Error,
                            code: code.map(str::to_string),
                            detail: Some(format!(
                                "Failed after {} attempts: {}",
                                attempt, e
                            )),
                            span: None,
                            source_kind: None,
                        };
                        let _ = documents.insert_error_block_as(
                            context_id,
                            &last_block_id,
                            &payload,
                            payload.summary_line(),
                            Some(PrincipalId::system()),
                        );
                        // Finalization publishes this failure after cleanup.
                        return Ok(TurnFlow::Failed {
                            turn_id, context_id,
                            principal_id: user_principal_id,
                            error: format!("LLM stream failed to start: {e}"),
                            origin,
                        });
                    }
                }
            }
        };

        // Process stream events
        let attempt_start_block = last_block_id;
        let mut open_content: Option<OpenContent> = None;
        let mut step_text_block: Option<kaijutsu_types::BlockId> = None;
        // Each pending invocation already has a durable call block, in the
        // order the provider sent the calls. A call whose arguments did not
        // parse carries the error it is answered with instead of dispatching;
        // it keeps its place so live and hydrated requests agree.
        let mut tool_calls: Vec<PendingCall> = vec![];
        // This inference's reply in stream order, for the next request
        // ([`LlmMessage::assistant_reply`], which hydration also uses).
        let mut assistant_content: Vec<ContentBlock> = Vec::new();
        // The provider stopped this inference at the output ceiling. Set by
        // the terminal `Done`; read at the bottom of the loop, where the turn
        // either continues with a notice or ends as `MaxTokens`.
        let mut output_ceiling_hit = false;
        // The provider paused this reply inside its hosted-tool loop.
        let mut paused = false;

        tracing::debug!("Entering stream event loop");
        let mut cancel_deadline = None;
        // Two-layer timeout: total wall-clock cap on the entire completion,
        // and a per-chunk idle guard for providers that open the connection
        // but stop sending tokens — both the backend's own when it set them.
        let idle_timeout = stream_timeouts.idle;
        let request_timeout = stream_timeouts.request;
        let total_deadline = tokio::time::sleep_until(
            *step_deadline.get_or_insert_with(|| tokio::time::Instant::now() + request_timeout),
        );
        tokio::pin!(total_deadline);
        let received_done = 'stream: loop {
            // Cancellation retains accepted output and may still report usage.
            // One absolute drain deadline prevents a trickling provider from
            // extending cancellation indefinitely.
            let event = if let Some(deadline) = cancel_deadline {
                match tokio::time::timeout_at(deadline, stream.next_event()).await {
                    Ok(Some(event)) => event,
                    Ok(None) => break 'stream false,
                    Err(_) => {
                        tracing::warn!(%context_id, "provider did not confirm cancellation before the drain deadline");
                        break 'stream false;
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = interrupt.cancel.cancelled() => {
                        tracing::info!("Hard interrupt: cancelling LLM stream for {}", context_id);
                        stream.cancel();
                        cancel_deadline = Some(tokio::time::Instant::now() + idle_timeout);
                        continue 'stream;
                    }
                    _ = &mut total_deadline => {
                        tracing::warn!(
                            "LLM stream exceeded total request timeout {:?} ({})",
                            request_timeout, context_id
                        );
                        stream.cancel();
                        StreamEvent::Error(StreamError::new(
                            StreamErrorKind::Timeout,
                            format!("LLM request timed out after {:?}", request_timeout),
                        ))
                    }
                    r = tokio::time::timeout(idle_timeout, stream.next_event()) => {
                        match r {
                            Ok(Some(ev)) => ev,
                            Ok(None) => break 'stream false,
                            Err(_) => {
                                tracing::warn!(
                                    "LLM stream idle for {:?} ({})",
                                    idle_timeout, context_id
                                );
                                stream.cancel();
                                StreamEvent::Error(StreamError::new(
                                    StreamErrorKind::Timeout,
                                    format!("LLM stream idle for {:?}", idle_timeout),
                                ))
                            }
                        }
                    }
                }
            };
            tracing::debug!("Received stream event: {:?}", event);
            if cancel_deadline.is_some() {
                match &event {
                    StreamEvent::Done { .. } => {},
                    StreamEvent::Error(error) => {
                        tracing::debug!(%context_id, %error, "provider stopped during cancellation");
                        break 'stream false;
                    }
                    _ => continue 'stream,
                }
            } else {
                validate_content_event(open_content, &event)?;
            }
            match event {
                StreamEvent::ThinkingStart => {
                    // Open a fresh reasoning entry for this block (its deltas
                    // append here; ThinkingEnd stamps its signature).
                    assistant_content.push(ContentBlock::Reasoning { text: String::new(), signature: None });
                    advance_past_non_history_blocks(&documents, context_id, &mut last_block_id);
                    let block_id = documents.insert_block_as(
                        context_id,
                        None,
                        Some(&last_block_id),
                        Role::Model,
                        BlockKind::Thinking,
                        "",
                        Status::Running,
                        ContentType::Plain,
                        Some(actor_principal),
                    )?;
                    turn_lease.track_block(block_id);
                    last_block_id = block_id;
                    open_content = Some(OpenContent::Thinking(block_id));
                }

                StreamEvent::ThinkingDelta(text) => {
                    let block_id = open_content.expect("validated thinking delta").id();
                    documents.append_text_as(context_id, &block_id, &text, Some(actor_principal))?;
                    let Some(ContentBlock::Reasoning { text: open, .. }) = assistant_content.last_mut() else {
                        unreachable!("ThinkingStart opened reasoning")
                    };
                    open.push_str(&text);
                }

                StreamEvent::ThinkingEnd { signature } => {
                    let block_id = open_content.take().expect("validated thinking end").id();
                    // Hydration needs the same bytes and verifier as this call.
                    if let Some(signature) = signature.filter(|signature| !signature.is_empty()) {
                        documents.set_signature(context_id, &block_id, Some(signature.clone()))?;
                        let Some(ContentBlock::Reasoning { signature: open, .. }) = assistant_content.last_mut() else {
                            unreachable!("ThinkingStart opened reasoning")
                        };
                        *open = Some(signature);
                    }
                    // Display-only summary precedes the completion status.
                    let thought = match assistant_content.last() {
                        Some(ContentBlock::Reasoning { text, .. }) => text.as_str(),
                        _ => unreachable!("ThinkingStart opened reasoning"),
                    };
                    if let Some(summary) = summarize_thinking(thought)
                        && let Err(error) = documents.set_summary(context_id, &block_id, summary) {
                        tracing::warn!(%error, "Failed to persist thinking summary");
                    }
                    documents.set_status(context_id, &block_id, Status::Done)?;
                }

                StreamEvent::TextStart => {
                    advance_past_non_history_blocks(&documents, context_id, &mut last_block_id);
                    let block_id = documents.insert_block_as(
                        context_id,
                        None,
                        Some(&last_block_id),
                        Role::Model,
                        BlockKind::Text,
                        "",
                        Status::Running,
                        ContentType::Plain,
                        Some(actor_principal),
                    )?;
                    turn_lease.track_block(block_id);
                    last_block_id = block_id;
                    open_content = Some(OpenContent::Text(block_id));
                    assistant_content.push(ContentBlock::Text { text: String::new() });
                    step_text_block = Some(block_id);
                    // This is the turn's model-text output. A later text
                    // block in the same turn supersedes it — Completed
                    // carries the LAST one, the model's final say.
                    output_block_id = Some(block_id);
                }

                StreamEvent::TextDelta(text) => {
                    let block_id = open_content.expect("validated text delta").id();
                    documents.append_text_as(context_id, &block_id, &text, Some(actor_principal))?;
                    // Citations may arrive before the block's last text.
                    let Some(ContentBlock::Text { text: open } | ContentBlock::CitedText { text: open, .. }) = assistant_content.last_mut() else {
                        unreachable!("TextStart opened text")
                    };
                    open.push_str(&text);
                }

                StreamEvent::TextCitations(citations) => {
                    let block_id = open_content.expect("validated text citations").id();
                    documents.set_provider_payload(context_id, &block_id, Some(provider_payload(&citations)))?;
                    let Some(open) = assistant_content.last_mut() else { unreachable!("TextStart opened text") };
                    let ContentBlock::Text { text } = std::mem::replace(open, ContentBlock::Text { text: String::new() }) else {
                        return Err(StreamFailure::Protocol("a text block carried its citations twice".into()));
                    };
                    *open = ContentBlock::CitedText { text, citations };
                }

                StreamEvent::TextEnd => {
                    let block_id = open_content.take().expect("validated text end").id();
                    documents.set_status(context_id, &block_id, Status::Done)?;
                }

                // The provider ran these itself: record them where they fell
                // in the reply, and dispatch nothing.
                StreamEvent::HostedCall { id, name, input, raw } => {
                    advance_past_non_history_blocks(&documents, context_id, &mut last_block_id);
                    let call = documents.insert_tool_call_as(context_id, None, Some(&last_block_id), &name,
                        input.clone(), Some(TypesToolKind::Hosted), Some(actor_principal), Some(id.clone()), None)?;
                    documents.set_provider_payload(context_id, &call, Some(provider_payload(&raw)))?;
                    turn_lease.track_block(call);
                    last_block_id = call;
                    hosted_calls.insert(id.clone(), call);
                    assistant_content.push(ContentBlock::HostedCall { id, name, input, raw });
                }

                StreamEvent::HostedResult { call_id, name, content, is_error, raw } => {
                    let Some(call) = hosted_calls.get(&call_id).copied() else {
                        return Err(StreamFailure::Protocol(format!(
                            "a hosted {name} result answers call {call_id}, which this reply did not make"
                        )));
                    };
                    advance_past_non_history_blocks(&documents, context_id, &mut last_block_id);
                    let status = if is_error { Status::Error } else { Status::Done };
                    let result = documents.insert_tool_result_as(context_id, &call, Some(&last_block_id), content.clone(),
                        status, None, Some(TypesToolKind::Hosted), Some(actor_principal), Some(call_id.clone()))?;
                    documents.set_provider_payload(context_id, &result, Some(provider_payload(&raw)))?;
                    documents.set_status(context_id, &call, Status::Done)?;
                    turn_lease.track_block(result);
                    last_block_id = result;
                    assistant_content.push(ContentBlock::HostedResult { call_id, name, content, is_error, raw });
                }

                StreamEvent::ToolUse { id, name, input, signature } => {
                    advance_past_non_history_blocks(&documents, context_id, &mut last_block_id);
                    let call = documents.insert_tool_call_as(context_id, None, Some(&last_block_id), &name,
                        input.clone(), Some(TypesToolKind::Builtin), Some(actor_principal), Some(id.clone()), None)?;
                    if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                        documents.set_signature(context_id, &call, Some(sig.to_string()))?;
                    }
                    turn_lease.track_block(call);
                    last_block_id = call;
                    assistant_content.push(ContentBlock::ToolUse { id: id.clone(), name: name.clone(), input: input.clone(), signature });
                    tool_calls.push(PendingCall { id, name, input, call, unparsed: None });
                }

                StreamEvent::ToolUseInvalid { id, name, arguments, error } => {
                    // The model made this call and waits on it. Record it with
                    // the arguments as they arrived and answer it with an error
                    // result: failing the turn tells the model nothing, and it
                    // ends the work with the call still unanswered.
                    let detail = format!(
                        "This call did not run: its arguments did not parse ({error}; {} bytes \
                         arrived). A call cut off at the output limit looks like this: make it \
                         again in smaller pieces — write a large file in several appends rather \
                         than one call.",
                        arguments.len(),
                    );
                    tracing::warn!(
                        %context_id, tool = %name, call = %id, bytes = arguments.len(), %error,
                        "Tool call arguments did not parse; answering the model with an error result"
                    );
                    // The raw text rides as one JSON field: the wire needs a
                    // valid object on both the call and its result, and this
                    // keeps what the model wrote where it can read it back.
                    let input = serde_json::json!({ "truncated_arguments": arguments });
                    let call = documents.insert_tool_call_as(context_id, None, Some(&last_block_id),
                        &name, input.clone(), Some(TypesToolKind::Builtin), Some(actor_principal),
                        Some(id.clone()), None)?;
                    turn_lease.track_block(call);
                    last_block_id = call;
                    assistant_content.push(ContentBlock::ToolUse { id: id.clone(), name: name.clone(), input: input.clone(), signature: None });
                    tool_calls.push(PendingCall { id, name, input, call, unparsed: Some(detail) });
                }

                StreamEvent::ToolResult { .. } => {
                    unreachable!("provider results are rejected by content validation");
                }

                StreamEvent::Done {
                    stop_reason,
                    input_tokens,
                    output_tokens,
                    extra,
                } => {
                    record_call_usage(
                        &kernel_db,
                        records_turn,
                        turn_id,
                        context_id,
                        provider.name(),
                        &model_name,
                        &build_opts.cache_breakpoints,
                        &mut usage_on_span,
                        input_tokens,
                        output_tokens,
                        &extra,
                        &stop_reason,
                    )?;
                    if let Some(crate::llm::UsageExtra::Council(c)) = &extra {
                        kernel.hud().record_council_done(context_id, c);
                        if let Some(block_id) = step_text_block
                            && let Some(stamp) = crate::hud::council_divider_stamp(c)
                            && let Err(error) = documents.set_summary(context_id, &block_id, stamp)
                        {
                            tracing::warn!(%error, "Failed to persist council telemetry summary");
                        }
                    }

                    if cancel_deadline.is_some() {
                        // Usage may arrive during cancellation, but its notice
                        // is a kernel fact and must not hydrate as model text.
                        let _ = documents
                            .insert_block_as(
                                context_id,
                                None,
                                Some(&last_block_id),
                                Role::System,
                                BlockKind::Text,
                                "⛔ Interrupted",
                                Status::Done,
                                ContentType::Plain,
                                Some(PrincipalId::system()),
                            )
                            .and_then(|bid| documents.set_ephemeral(context_id, &bid, true));
                        break 'stream true;
                    }
                    // Preserve truncation. Each completion replaces the previous
                    // iteration's reason; refusal and stop_sequence use EndTurn
                    // until the public stop-reason type distinguishes them.
                    match stop_reason.as_deref() {
                        Some("refusal") => {
                            tracing::warn!(
                                "LLM stream ended with stop_reason=refusal for {context_id} \
                                 — the model declined to answer; reported to the turn \
                                 outcome as EndTurn until the wire has a dedicated \
                                 Refusal stop reason"
                            );
                        }
                        Some("stop_sequence") => {
                            tracing::info!(
                                "LLM stream ended with stop_reason=stop_sequence for \
                                 {context_id}; reported to the turn outcome as EndTurn"
                            );
                        }
                        _ => {}
                    }
                    stop_reason_out = turn_stop_reason(stop_reason.as_deref());
                    output_ceiling_hit = stop_reason_out == TurnStopReason::MaxTokens;
                    paused = stop_reason.as_deref() == Some("pause_turn");
                    tracing::info!(
                        "LLM stream completed: stop_reason={:?}, tokens_in={:?}, tokens_out={:?}{}",
                        stop_reason,
                        input_tokens,
                        output_tokens,
                        usage_log_suffix(&extra)
                    );
                    break 'stream true;
                }

                StreamEvent::Error(err) => {
                    if let Some(spent) = &err.usage {
                        record_call_usage(
                            &kernel_db,
                            records_turn,
                            turn_id,
                            context_id,
                            provider.name(),
                            &model_name,
                            &build_opts.cache_breakpoints,
                            &mut usage_on_span,
                            spent.input_tokens,
                            spent.output_tokens,
                            &spent.extra,
                            &None,
                        )?;
                    }
                    if err.kind == StreamErrorKind::CapacityCut {
                        usage_on_span.cuts += 1;
                        tracing::warn!(
                            %context_id, step = iteration, attempt = step_attempt, reason = %err,
                            "provider cut the stream"
                        );
                    }
                    // Retry transient mid-stream errors only before any block is written.
                    if last_block_id == attempt_start_block
                        && !signoff_call
                        && stream_retries < MAX_LLM_RETRIES
                        && err.kind.retry_disposition() == RetryDisposition::Transient
                        && tokio::time::Instant::now() < total_deadline.deadline()
                    {
                        stream_retries += 1;
                        let delay = retry_backoff(stream_retries, backoff_entropy());
                        tracing::info!(
                            %context_id, step = iteration, kind = ?err.kind,
                            "sending the step again, retry {stream_retries}/{MAX_LLM_RETRIES} in {delay:?}"
                        );
                        tokio::select! {
                            biased;
                            _ = interrupt.cancel.cancelled() => {
                                stop_reason_out = TurnStopReason::Cancelled { immediate: true };
                                break 'agentic;
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                        resending = true;
                        continue 'agentic;
                    }
                    if err.kind.is_refusal() {
                        // A refusal repeats for the same request: log how the
                        // request was shaped, so the next one can be compared
                        // with the turns before it. Shape and sizes only.
                        tracing::error!(
                            target: "llm.refusal",
                            %context_id, %turn_id, step = iteration, attempt = step_attempt,
                            provider = provider.name(), code = err.kind.label(),
                            request_id = err.request_id.as_deref().unwrap_or("none"),
                            request = %crate::llm::stream::request_shape(&build_opts, &messages),
                            "the provider refused the request: {}", err.message
                        );
                    }
                    tracing::error!("LLM stream error: {}", err);
                    // What people read, and what the failure event carries: the
                    // provider's own words for a refusal, without the code the
                    // kernel keeps for its log.
                    let refusal = err.kind.is_refusal();
                    let shown = if refusal { err.message.clone() } else { err.to_string() };
                    let payload = kaijutsu_types::ErrorPayload {
                        category: kaijutsu_types::ErrorCategory::Stream,
                        severity: kaijutsu_types::ErrorSeverity::Error,
                        code: None,
                        detail: Some(shown.clone()),
                        span: None,
                        source_kind: None,
                    };
                    let error_block = documents.insert_error_block_as(
                        context_id,
                        &last_block_id,
                        &payload,
                        payload.summary_line(),
                        Some(PrincipalId::system()),
                    );
                    if refusal {
                        if let Ok(error_block) = &error_block {
                            settle_refusal(&documents, &kernel_db, context_id, error_block);
                        }
                        turn_lease.record_refusal();
                    }
                    // The outer owner settles open blocks before publishing failure.
                    return Ok(TurnFlow::Failed {
                        turn_id, context_id,
                        principal_id: user_principal_id,
                        error: format!("LLM stream error: {shown}"),
                        origin,
                    });
                }
            }
        };
        if !received_done && cancel_deadline.is_none() {
            return Err(StreamFailure::Protocol("stream ended before Done".into()));
        }
        stream_retries = 0;

        // Hard cancellation ends with a retained fragment, never a score delivery.
        if cancel_deadline.is_some() {
            stop_reason_out = TurnStopReason::Cancelled { immediate: true };
            break;
        }
        if !carried_input.is_empty() {
            kernel.turns().settle_input(context_id, turn_id, &std::mem::take(&mut carried_input));
        }

        if !paused_reply.is_empty() {
            match messages.pop() {
                Some(paused) if paused.role == crate::llm::Role::Assistant => {}
                other => {
                    return Err(StreamFailure::Protocol(format!(
                        "a resumed reply expected its paused reply last in the request, found {other:?}"
                    )));
                }
            }
            let mut reply = std::mem::take(&mut paused_reply);
            reply.append(&mut assistant_content);
            assistant_content = reply;
        }

        // Check if we need to execute tools (presence of tool calls signals `tool_use`).
        if tool_calls.is_empty() {
            // A paused reply resumes when the same request goes again with
            // the reply last and nothing after it.
            if paused && !interrupt.cancel.is_cancelled() {
                if pause_continuations < MAX_PAUSE_CONTINUATIONS {
                    pause_continuations += 1;
                    tracing::info!(%context_id, continuation = pause_continuations, limit = MAX_PAUSE_CONTINUATIONS,
                        "the provider paused its reply inside a hosted tool; resuming it");
                    paused_reply = std::mem::take(&mut assistant_content);
                    let Some(reply) = LlmMessage::assistant_reply(paused_reply.clone()) else {
                        return Err(StreamFailure::Protocol("the provider paused a reply that holds nothing to resume".into()));
                    };
                    messages.push(reply);
                    continue 'agentic;
                }
                tracing::warn!(%context_id, limit = MAX_PAUSE_CONTINUATIONS,
                    "the provider paused its reply again after the resume limit; the turn ends with it paused");
            }
            // The rotation signoff is one inference and no more: a reply in
            // words ends the turn here, whatever it said. No notice asks for a
            // tool call, no ceiling continuation spends another inference, and
            // input that arrived meanwhile waits for the successor.
            if signoff_call {
                tracing::info!(
                    %context_id,
                    "the rotation signoff inference replied; the turn ends and the rotation settles"
                );
                break;
            }
            // A rotation can be asked for at any point the turn runs, including
            // under an inference that answered in words. It still earns its one
            // signoff call: replay the reply, say what is happening, and take
            // that call before the turn ends.
            if interrupt.signoff_requested() {
                signoff_call = true;
                tracing::info!(%context_id, "a rotation was asked for during this reply; taking one signoff call");
                if signoff.is_none() {
                    signoff = signoff_surface(&kernel, context_id, &tool_ctx).await;
                }
                if let Some(assistant) = LlmMessage::assistant_reply(std::mem::take(&mut assistant_content)) {
                    messages.push(assistant);
                }
                let notice = rotation_signoff_notice(
                    turn_lease.pending_rotation().map(|rotation| rotation.successor),
                    signoff.is_some(),
                );
                instruct(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id, mailbox,
                    conversation_cache.media_cache(), &mut messages, &mut last_block_id,
                    &mut carried_input, &notice).await?;
                continue 'agentic;
            }
            // Continue after output-ceiling truncation up to `MAX_OUTPUT_CEILING_CONTINUATIONS`
            // (skipped if a beat is waiting or an interrupt is pending).
            let stop = CeilingStop {
                ceiling: output_ceiling_hit,
                continuations_spent: ceiling_continuations,
                timed_delivery: turn_lease.owes_timed_delivery(),
                cancelled: interrupt.cancel.is_cancelled(),
                stopping_after_turn: interrupt
                    .stop_after_turn
                    .load(std::sync::atomic::Ordering::Relaxed),
            };
            if stop.continues() {
                ceiling_continuations += 1;
                // Replay what arrived so the model can continue from it.
                if let Some(assistant) = LlmMessage::assistant_reply(std::mem::take(&mut assistant_content)) {
                    messages.push(assistant);
                }
                let limit = if provider.sends_output_limit() && let Some(max) = build_opts.max_tokens {
                    format!("the output limit of {max} tokens")
                } else {
                    "the provider's output limit".to_string()
                };
                let notice = format!(
                    "Your last response stopped at {limit}. \
                     Continue from where you \
                     stopped. Finish briefly. Use a tool only if the task still requires one.",
                );
                tracing::warn!(
                    %context_id,
                    continuation = ceiling_continuations,
                    limit = MAX_OUTPUT_CEILING_CONTINUATIONS,
                    "Inference stopped at the output ceiling; continuing the turn with a notice"
                );
                // A write fault fails the turn, like every other block this
                // stream authors for the model (`?` on the provider content
                // writes above): the notice and the message sent are one
                // fact, and continuing with only the wire copy would send an
                // instruction no later hydration can reproduce.
                instruct(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id, mailbox, conversation_cache.media_cache(),
                    &mut messages, &mut last_block_id, &mut carried_input, &notice).await?;
                continue 'agentic;
            }
            if output_ceiling_hit {
                // The turn ends here. Report why it did not continue, and let
                // a requested interrupt name the ending it caused — the same
                // reason the top of the loop would have published.
                if stop.cancelled {
                    stop_reason_out = TurnStopReason::Cancelled { immediate: true };
                } else if stop.stopping_after_turn {
                    stop_reason_out = TurnStopReason::Cancelled { immediate: false };
                }
                tracing::warn!(
                    %context_id,
                    decision = ?stop,
                    "Output ceiling reached and the turn does not continue"
                );
            }
            if let Some(assistant) = LlmMessage::assistant_reply(std::mem::take(&mut assistant_content)) {
                messages.push(assistant);
            }
            // A turn that runs to `done` ends its task by calling it. Text
            // alone is narration, not an ending: ask for a tool call or
            // `done`, up to `MAX_DONE_NUDGES` times. A turn a person prompted
            // on an interactive kernel ends on text, because the person
            // answers it. The other guards are the ceiling's: no notice for
            // an inference that will not run. Input pending here rides with
            // the notice.
            if runs_to_done && !output_ceiling_hit && done_nudges < MAX_DONE_NUDGES
                && !stop.timed_delivery && !stop.cancelled && !stop.stopping_after_turn
            {
                done_nudges += 1;
                let notice = "You replied without a tool call, so the task is still open. If it is \
                    finished, blocked, or you are giving up, call `done` with a summary. Otherwise \
                    continue with a tool call.";
                tracing::info!(%context_id, nudge = done_nudges, limit = MAX_DONE_NUDGES,
                    "Text-only reply in a context offered `done`; continuing the turn with a notice");
                instruct(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id, mailbox, conversation_cache.media_cache(),
                    &mut messages, &mut last_block_id, &mut carried_input, notice).await?;
                continue 'agentic;
            }
            // Input that arrived during the final inference earns the turn
            // another one when its wake says so. A stopping turn, or one a
            // beat waits on, leaves input pending for the turn's end.
            if takes_live_input(&interrupt, turn_lease) && deliver_live_input(&kernel, &documents,
                &kernel_db, &media_slots, context_id, turn_id, mailbox, conversation_cache.media_cache(), &mut messages,
                &mut last_block_id, &mut carried_input, Delivery::FinalInference).await?
            {
                continue 'agentic;
            }
            if runs_to_done {
                tracing::warn!(%context_id, nudges = done_nudges, "The turn ended without `done`");
            }
            tracing::debug!("Agentic loop complete - no tool calls this iteration");
            break;
        }

        // Execute tools concurrently — the kernel sequences concurrent block inserts
        tracing::debug!("Executing {} tool calls concurrently", tool_calls.len());

        // A completed shell call can change the durable cwd during a turn.
        // Use one snapshot for both file ordering and dispatch in this batch.
        let mut tool_ctx = tool_ctx.clone();
        tool_ctx.cwd = super::shell_state::context_cwd(&kernel, context_id).map_err(StreamFailure::ToolCwd)?;

        // Every Running result lands, in call order, after the last block the
        // inference streamed, before any call runs (`place_running_result`).
        let mut placed = Vec::with_capacity(tool_calls.len());
        let mut after = last_block_id;
        for pending in &tool_calls {
            after = place_running_result(&documents, context_id, pending.call, after, &pending.id, turn_lease)?;
            placed.push(after);
        }

        // `done` calls in this batch; one that succeeds ends the turn below.
        let done_calls: Vec<String> = tool_calls.iter()
            .filter(|pending| offers_done && pending.name == DONE_TOOL && pending.unparsed.is_none())
            .map(|pending| pending.id.clone())
            .collect();
        // What each `done` call reported, read before the calls are consumed.
        let done_reports: Vec<(String, crate::rc::DoneReport)> = tool_calls.iter()
            .filter(|pending| done_calls.contains(&pending.id))
            .filter_map(|pending| Some((pending.id.clone(), crate::rc::DoneReport {
                status: pending.input.get("status")?.as_str()?.to_string(),
                feedback: pending.input.get("feedback")?.as_str()?.trim().to_string(),
            })))
            .collect();

        // Calls that write the same file run in call order: each waits for the
        // one before it on that file. Run together, a second edit reads a file
        // the first is still changing. Everything else runs concurrently.
        //
        // The key is the instance the call resolves to plus the file's path:
        // two different file backends writing the same path name two different
        // files, so they run side by side. The model names a tool by its
        // visible name, which a collision qualifies as `instance__tool`; the
        // binding resolves it back to the real tool, so an `edit` still keys
        // as one even when two instances expose it.
        let binding = kernel.broker().binding(&context_id).await;
        let resolve_tool = |visible: &str| -> (String, Option<crate::mcp::InstanceId>) {
            match binding.as_ref().and_then(|b| b.resolve(visible)) {
                Some((instance, tool)) => (tool.clone(), Some(instance.clone())),
                None => (visible.to_owned(), None),
            }
        };
        let mut file_turns: std::collections::HashMap<(Option<crate::mcp::InstanceId>, std::path::PathBuf), tokio::sync::oneshot::Receiver<()>> =
            std::collections::HashMap::new();
        let file_order: Vec<_> = tool_calls.iter().map(|pending| {
            let (tool, instance) = resolve_tool(&pending.name);
            let path = pending.unparsed.is_none().then(|| written_file(&tool, &pending.input, tool_ctx.cwd.as_deref())).flatten()?;
            let (finished, next) = tokio::sync::oneshot::channel();
            Some((file_turns.insert((instance, path), next), finished))
        }).collect();

        // A rotation signoff batch runs `done` and nothing else: anything the
        // model names beyond that surface is refused before dispatch, and
        // `done` answers from the registered `builtin.turn` server, never
        // through this context's loadout.
        let signoff_done = signoff_call && offers_done;
        let signoff_server = signoff.as_ref().map(|surface| surface.server.clone());

        // Signal cancellation on the first persistence fault, but join every
        // admitted call before terminal cleanup. Dropping siblings here would
        // leave side effects without their final result.
        let futures = tool_calls.into_iter().zip(placed).zip(file_order).map(|((PendingCall { id: tool_use_id, name: tool_name, input, call, unparsed, .. }, placed), file_order)| {
            let kernel = kernel.clone();
            let documents = documents.clone();
            let tool_ctx = tool_ctx.clone();
            let interrupt = interrupt.clone();
            let signoff_call = signoff_call;
            let signoff_done = signoff_done;
            let signoff_server = signoff_server.clone();
            async move {
                let finished = match file_order {
                    Some((before, finished)) => {
                        // A dropped sender means the earlier call ended; go on.
                        if let Some(before) = before { let _ = before.await; }
                        Some(finished)
                    }
                    None => None,
                };
                let result = match unparsed {
                    Some(detail) => answer_unparsed_call(&documents, context_id, call, placed, detail),
                    None if signoff_call && !(signoff_done && tool_name == DONE_TOOL) =>
                        answer_unoffered_signoff_call(&documents, context_id, call, placed, &tool_name),
                    None if signoff_call => match signoff_server.as_ref() {
                        Some(server) => answer_signoff_done(&documents, context_id, server, &tool_name, &input,
                            &tool_ctx, interrupt.cancel.clone(), call, placed).await,
                        None => answer_unoffered_signoff_call(&documents, context_id, call, placed, &tool_name),
                    },
                    None => dispatch_recorded_tool_result(&documents, context_id, &kernel, &tool_name, &input,
                        &tool_ctx, interrupt.cancel.clone(), &interrupt, call, placed).await,
                };
                if let Some(finished) = finished { let _ = finished.send(()); }
                match result {
                    Ok((result, anchor)) => Ok((ContentBlock::ToolResult {
                        tool_use_id, content: result.content, is_error: result.is_error,
                    }, anchor)),
                    Err(error) => {
                        tracing::error!(%tool_name, %tool_use_id, %error, "tool persistence failed");
                        interrupt.hard();
                        Err(error)
                    }
                }
            }
        });
        let results = futures::future::join_all(futures).await;
        let mut tool_results = Vec::new();
        for result in results {
            let (content, anchor) = result?;
            tool_results.push(content);
            last_block_id = anchor;
        }

        // The reply as it streamed; it made tool calls, so it stands.
        messages.extend(LlmMessage::assistant_reply(std::mem::take(&mut assistant_content)));

        // The report of the `done` call that succeeded, for the `done` rc verb.
        // A sibling's failure does not hide it: a rotation signoff refuses
        // anything but `done`, and that refusal is not the report's fault.
        let done_report = done_reports.into_iter().find(|(id, _)| tool_results.iter().any(|result| matches!(result,
            ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if tool_use_id == id)))
            .map(|(_, report)| report);
        // `done` ends the turn only from a batch where nothing failed: the
        // model reads a sibling's failure before it can finish.
        let done = done_report.is_some()
            && !tool_results.iter().any(|result| matches!(result, ContentBlock::ToolResult { is_error: true, .. }));

        // Add user message with tool results
        messages.push(LlmMessage::tool_results(tool_results));

        // A rotation requested during this turn asks for one signoff
        // inference: say so, and take it next with `done` alone offered. A
        // `done` in the same batch does not shorten the turn — the signoff
        // call is the report the rotation leaves behind.
        if !signoff_call && interrupt.signoff_requested() {
            signoff_call = true;
            // Built here, not with the turn: only a rotation needs `done` on a
            // loadout that may never have granted `builtin.turn`.
            if signoff.is_none() {
                signoff = signoff_surface(&kernel, context_id, &tool_ctx).await;
            }
            let notice = rotation_signoff_notice(
                turn_lease.pending_rotation().map(|rotation| rotation.successor),
                signoff.is_some(),
            );
            tracing::info!(%context_id, "a rotation was asked for inside this turn; taking one signoff call");
            instruct(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id, mailbox,
                conversation_cache.media_cache(), &mut messages, &mut last_block_id,
                &mut carried_input, &notice).await?;
            continue 'agentic;
        }
        // The signoff call's batch is the turn's last: record the `done` it
        // carried, if any, and end, whatever else the model named.
        if signoff_call {
            if let Some(report) = done_report {
                turn_lease.record_done(report);
            }
            tracing::info!(%context_id, "the rotation signoff call ran; the turn ends and the rotation settles");
            break;
        }
        // The model called `done`, it succeeded, and nothing beside it failed:
        // the task is over, so the turn ends after this batch. Input that arrived meanwhile stays
        // pending for the turn's end, like input after a final inference.
        if done {
            tracing::info!(%context_id, "The model called `done`; the turn ends");
            if let Some(report) = done_report {
                turn_lease.record_done(report);
            }
            break;
        }
        // Input that arrived during this round joins here, after its
        // results: the next request already extends the cached prefix here.
        if takes_live_input(&interrupt, turn_lease) {
            deliver_live_input(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id, mailbox,
                conversation_cache.media_cache(), &mut messages, &mut last_block_id,
                &mut carried_input, Delivery::ToolRound).await?;
        }

        // Each mutation is now journaled via journal_op — no explicit checkpoint needed.

        // Loop continues - re-prompt with tool results
    }

    // Conversation history is already persisted in the per-context lock.
    // The MutexGuard drops when this function returns.
    tracing::debug!(
        "Conversation cache updated: {} messages for cell {}",
        messages.len(),
        context_id
    );

    let turn_span = tracing::Span::current();
    turn_span.record("turn.stop_reason", stop_reason_out.as_str());
    turn_span.record("turn.origin", origin.as_str());
    Ok(TurnFlow::Completed {
        turn_id, context_id,
        principal_id: user_principal_id,
        output_block_id,
        reason: stop_reason_out,
        origin,
    })
}

#[cfg(test)]
mod usage_log_tests {
    use super::usage_log_suffix;
    use crate::llm::{ClaudeUsageExtra, OpenAiCompatUsageExtra, UsageExtra};

    #[test]
    fn no_extra_leaves_the_line_unchanged() {
        assert_eq!(usage_log_suffix(&None), "");
    }

    #[test]
    fn claude_logs_additive_cache_counts() {
        let extra = Some(UsageExtra::Claude(ClaudeUsageExtra {
            cache_read_input_tokens: 12000,
            cache_creation_input_tokens: 345, cache_creation_1h_input_tokens: 0,
            ..Default::default()
        }));
        assert_eq!(usage_log_suffix(&extra), ", cache_read=12000, cache_write=345");
    }

    #[test]
    fn openai_compat_logs_hit_and_miss_under_other_names() {
        let extra = Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
            prompt_cache_hit_tokens: 900,
            prompt_cache_miss_tokens: 100,
            reasoning_tokens: 7,
            prompt_cache_write_tokens: 0, ..Default::default()
        }));
        assert_eq!(usage_log_suffix(&extra), ", cache_hit=900, cache_miss=100");
    }
}

#[cfg(test)]
mod publish_tests {
    //! End-to-end tests of `process_llm_stream` terminal `TurnFlow` publication.
    use super::*;
    use crate::block_store::{BlockStore, DocumentKind};
    use crate::flows::{FlowBus, SharedBlockFlowBus};
    use crate::kernel_db::KernelDb;
    use crate::llm::{MockClient, Provider};
    use kaijutsu_types::SessionId;

    use crate::runtime::interrupt::ContextInterruptState;
    use crate::runtime::turn_state::ConversationCache;

    /// Build the args and run one `process_llm_stream` against a Mock provider.
    /// Returns the documents store and the principal so the caller can inspect
    /// the inserted blocks.
    async fn drive_one_turn(
        origin: TurnOrigin,
        kernel: Arc<Kernel>,
    ) -> (SharedBlockStore, ContextId, PrincipalId) {
        drive_turn_with(
            origin,
            kernel,
            Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n")),
            |_| {},
        )
        .await
    }

    /// Upper bound on the `process_llm_stream` future, checked on every driven
    /// turn. The measured size is about 3 KB with `run_llm_stream` boxed and
    /// 21 KB without.
    const TURN_FUTURE_MAX_BYTES: usize = 8 * 1024;

    /// The general form: pick the provider, and get a chance to arm the
    /// interrupt state *before* the stream starts (how the cancel paths are
    /// driven — a cancel already pending when the loop first looks is the
    /// deterministic stand-in for one that lands mid-turn).
    async fn drive_turn_with(
        origin: TurnOrigin,
        kernel: Arc<Kernel>,
        provider: Provider,
        arm_interrupt: impl FnOnce(&Arc<ContextInterruptState>),
    ) -> (SharedBlockStore, ContextId, PrincipalId) {
        drive_turn_with_write_fault(origin, kernel, provider, arm_interrupt, 0).await
    }

    async fn drive_turn_with_write_fault(
        origin: TurnOrigin,
        kernel: Arc<Kernel>,
        provider: Provider,
        arm_interrupt: impl FnOnce(&Arc<ContextInterruptState>),
        rejected_write: usize,
    ) -> (SharedBlockStore, ContextId, PrincipalId) {
        drive_turn_offering(origin, kernel, provider, arm_interrupt, rejected_write, vec![], vec![]).await
    }

    /// The `done` tool as a roster offers it.
    fn done_tool() -> ToolDefinition {
        ToolDefinition { name: "done".into(), description: "end the task".into(), input_schema: serde_json::json!({"type": "object"}) }
    }

    async fn drive_turn_offering(
        origin: TurnOrigin,
        kernel: Arc<Kernel>,
        provider: Provider,
        arm_interrupt: impl FnOnce(&Arc<ContextInterruptState>),
        rejected_write: usize,
        tools: Vec<ToolDefinition>,
        mut bind: Vec<crate::mcp::InstanceId>,
    ) -> (SharedBlockStore, ContextId, PrincipalId) {
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        if tools.iter().any(|tool| tool.name == DONE_TOOL) {
            // Registered as server boot registers it, and granted as a
            // coder's rc grants it: `*` does not cover `builtin.turn`.
            kernel.broker().register(Arc::new(crate::mcp::servers::BuiltinTurnServer::new()),
                crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
            bind.push(crate::mcp::InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE));
        }
        if !bind.is_empty() {
            kernel.broker().set_binding(ctx, crate::mcp::ContextToolBinding::with_instances(bind)).await.unwrap();
            // The turn's roster resolves visible names, as a real turn's does.
            let visible = kernel.broker().list_visible_tools(ctx, &crate::mcp::CallContext::test()).await.unwrap();
            for tool in &tools {
                assert!(visible.iter().any(|(name, _)| name == &tool.name), "{} is visible", tool.name);
            }
        }

        let player = PrincipalId::new();
        // The user/seed block the turn anchors after.
        let after = documents
            .insert_block_as(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "write a phrase",
                Status::Done,
                ContentType::Plain,
                Some(player),
            )
            .unwrap();

        documents.arm_accept_fault(rejected_write);

        let provider = Arc::new(provider);
        let kernel_db = kernel.kernel_db().clone();
        let conversation_cache = Arc::new(ConversationCache::new(8));
        let interrupt = ContextInterruptState::new();
        arm_interrupt(&interrupt);
        let tool_ctx = crate::ExecContext::new(
            player,
            ctx,
            std::path::PathBuf::from("/"),
            SessionId::new(),
            kernel.id(),
        );

        let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
        let turn = process_llm_stream(
            provider,
            documents.clone(),
            ctx,
            "mock-model".to_string(),
            kernel.clone(),
            kernel_db,
            tools,
            after,
            "system".to_string(),
            Some(1024),
            None,
            StreamTimeouts::from_policy(kernel.timeouts()),
            SlotTunables::default(),
            conversation_cache,
            player,
            None,
            tool_ctx,
            interrupt,
            turn_lease,
            origin,
            None,
        );
        let size = std::mem::size_of_val(&turn);
        assert!(
            size <= TURN_FUTURE_MAX_BYTES,
            "a_turn_future_stays_small: the process_llm_stream future is {size} bytes, over {TURN_FUTURE_MAX_BYTES}. \
             A 2 MB thread overflows when the turn path's frames grow; Box::pin the new large future where it is awaited."
        );
        turn
        .await;

        (documents, ctx, player)
    }

    #[tokio::test]
    async fn provider_framing_rejects_missing_or_mismatched_content_boundaries() {
        let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
        let tool = || StreamEvent::ToolUse { id: "unrun".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None };
        let cases = vec![
            ("text delta without start", vec![StreamEvent::TextDelta("unframed bytes".into()), done()]),
            ("thinking delta without start", vec![StreamEvent::ThinkingDelta("unframed bytes".into()), done()]),
            ("text end without start", vec![StreamEvent::TextEnd, done()]),
            ("thinking end without start", vec![StreamEvent::ThinkingEnd { signature: Some("orphan signature".into()) }, done()]),
            ("text in thinking", vec![StreamEvent::ThinkingStart, StreamEvent::TextDelta("wrong-kind bytes".into()), StreamEvent::ThinkingEnd { signature: None }, done()]),
            ("thinking in text", vec![StreamEvent::TextStart, StreamEvent::ThinkingDelta("wrong-kind bytes".into()), StreamEvent::TextEnd, done()]),
            ("text end during thinking", vec![StreamEvent::ThinkingStart, StreamEvent::TextEnd, done()]),
            ("thinking end during text", vec![StreamEvent::TextStart, StreamEvent::ThinkingEnd { signature: Some("wrong signature".into()) }, done()]),
            ("nested start", vec![StreamEvent::TextStart, StreamEvent::ThinkingStart, StreamEvent::ThinkingEnd { signature: None }, done()]),
            ("tool inside text", vec![StreamEvent::TextStart, tool(), StreamEvent::TextEnd, done()]),
            ("provider result", vec![StreamEvent::ToolResult { tool_use_id: "invented".into(), content: "invented result".into(), is_error: false }, done()]),
            ("done inside text", vec![StreamEvent::TextStart, StreamEvent::TextDelta("partial".into()), done()]),
            ("empty EOF", vec![]),
            ("closed content EOF", vec![StreamEvent::TextStart, StreamEvent::TextDelta("retained".into()), StreamEvent::TextEnd]),
            ("pending tool EOF", vec![tool()]),
        ];
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            for (case, events) in cases {
                let kernel = Arc::new(Kernel::new_ephemeral("provider-framing").await);
                let mut terminal = kernel.turn_flows().subscribe("turn.*");
                let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]));
                let (documents, ctx, _) = drive_turn_with(TurnOrigin::Interactive, kernel, provider, |_| {}).await;
                let event = terminal.try_recv().expect("one terminal event").payload;
                let TurnFlow::Failed { error, .. } = event else { panic!("{case}: {event:?}") };
                assert!(error.starts_with("Invalid provider stream:"), "{case}: {error}");
                assert!(terminal.try_recv().is_none());
                let blocks = documents.block_snapshots(ctx).unwrap();
                assert!(!blocks.iter().any(|b| b.status == Status::Running));
                assert!(!blocks.iter().any(|b| b.content.contains("wrong-kind bytes") || b.content.contains("unframed bytes")));
                assert!(!blocks.iter().any(|b| b.kind == BlockKind::ToolResult), "{case}: malformed stream must not dispatch tools");
                assert!(!blocks.iter().any(|b| b.kind == BlockKind::Text && b.signature.is_some()));
            }
        }).await;
    }

    #[tokio::test(start_paused = true)]
    async fn provider_framing_done_ends_the_stream_without_waiting_for_eof() {
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            for trailing in [false, true] {
                let kernel = Arc::new(Kernel::new_ephemeral("terminal-framing").await);
                let mut terminal = kernel.turn_flows().subscribe("turn.*");
                let mut events = vec![StreamEvent::TextStart, StreamEvent::TextDelta("accepted output".into()), StreamEvent::TextEnd,
                    StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None }];
                if trailing { events.extend([StreamEvent::TextStart, StreamEvent::TextDelta("after terminal".into()), StreamEvent::TextEnd]); }
                let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]).hangs_when_exhausted());
                let (documents, ctx, _) = tokio::time::timeout(std::time::Duration::from_secs(1),
                    drive_turn_with(TurnOrigin::Interactive, kernel, provider, |_| {})).await.expect("Done is terminal; no EOF wait");
                let event = terminal.try_recv().unwrap().payload;
                let TurnFlow::Completed { output_block_id: Some(output), .. } = event else { panic!("{event:?}") };
                assert_eq!(documents.get_block_snapshot(ctx, &output).unwrap().unwrap().content, "accepted output");
                assert!(!documents.block_snapshots(ctx).unwrap().iter().any(|b| b.content == "after terminal"));
                assert!(terminal.try_recv().is_none());
            }
        }).await;
    }

    #[tokio::test(start_paused = true)]
    async fn provider_framing_cancel_drain_has_one_deadline_and_preserves_accepted_prefix() {
        use std::time::Duration;
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("cancel-framing").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
                llm_idle_timeout: Duration::from_millis(40), ..Default::default()
            }));
            let mut terminal = kernel.turn_flows().subscribe("turn.*");
            let mut events = vec![StreamEvent::TextStart, StreamEvent::TextDelta("accepted prefix".into())];
            events.extend((0..100).map(|_| StreamEvent::TextDelta("after cancel".into())));
            let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events])
                .with_event_delay(Duration::from_millis(10)).hangs_when_exhausted());
            let (documents, ctx, _) = tokio::time::timeout(Duration::from_millis(100),
                drive_turn_with(TurnOrigin::Interactive, kernel, provider, |interrupt| {
                    let interrupt = interrupt.clone();
                    tokio::task::spawn_local(async move {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        interrupt.hard();
                    });
                })).await.expect("trickling events must not extend cancellation");
            let event = terminal.try_recv().unwrap().payload;
            assert!(matches!(event, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }));
            let blocks = documents.block_snapshots(ctx).unwrap();
            let partial = blocks.iter().find(|block| block.role == Role::Model && block.kind == BlockKind::Text).unwrap();
            assert_eq!(partial.content, "accepted prefix");
            assert_eq!(partial.status, Status::Error);
            assert!(terminal.try_recv().is_none());
        }).await;
    }

    #[tokio::test(start_paused = true)]
    async fn provider_framing_requested_cancel_wins_over_a_ready_terminal() {
        use std::time::Duration;
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            for ending in ["error", "eof", "done"] {
                for _ in 0..16 {
                    let kernel = Arc::new(Kernel::new_ephemeral("cancel-terminal-race").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
                        llm_idle_timeout: Duration::from_millis(40), ..Default::default()
                    }));
                    let mut terminal = kernel.turn_flows().subscribe("turn.*");
                    let mut events = vec![StreamEvent::TextStart, StreamEvent::TextDelta("accepted prefix".into())];
                    match ending {
                        "error" => events.push(StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "transport stopped"))),
                        "done" => events.push(StreamEvent::Done { stop_reason: None, input_tokens: None, output_tokens: None, extra: None }),
                        _ => {},
                    }
                    let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]).with_event_delay(Duration::from_millis(10)));
                    let interrupt = Arc::new(parking_lot::Mutex::new(None));
                    let armed = interrupt.clone();
                    let mut turn = Box::pin(drive_turn_with(TurnOrigin::Interactive, kernel, provider,
                        move |state| *armed.lock() = Some(state.clone())));
                    // Poll through the accepted prefix, then make the provider's
                    // terminal and cancellation ready before polling either.
                    for _ in 0..3 {
                        assert!(futures::poll!(turn.as_mut()).is_pending());
                        tokio::time::advance(Duration::from_millis(10)).await;
                    }
                    interrupt.lock().as_ref().unwrap().hard();
                    let (documents, ctx, _) = turn.await;
                    let event = terminal.try_recv().unwrap().payload;
                    assert!(matches!(event, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }), "{ending}: {event:?}");
                    let blocks = documents.block_snapshots(ctx).unwrap();
                    let partial = blocks.iter().find(|block| block.role == Role::Model && block.kind == BlockKind::Text).unwrap();
                    assert_eq!(partial.content, "accepted prefix");
                    assert_eq!(partial.status, Status::Error);
                    assert!(terminal.try_recv().is_none());
                }
            }
        }).await;
    }

    #[tokio::test]
    async fn rejected_provider_content_writes_fail_the_turn() {
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            for thinking in [false, true] {
                // Insert, append, optional thinking signature/summary, final status.
                for rejected_write in 1..=if thinking { 5 } else { 3 } {
                    let kernel = Arc::new(Kernel::new_ephemeral("content-write-refusal").await);
                    let mut terminal = kernel.turn_flows().subscribe("turn.*");
                    let mut events = if thinking { vec![StreamEvent::ThinkingStart,
                        StreamEvent::ThinkingDelta("reasoning must survive hydration".into()),
                        StreamEvent::ThinkingEnd { signature: Some("signed-reasoning".into()) }] }
                    else { vec![StreamEvent::TextStart, StreamEvent::TextDelta("required output".into()), StreamEvent::TextEnd] };
                    events.push(StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None });
                    let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]));
                    let (documents, ctx, _) = drive_turn_with_write_fault(
                        TurnOrigin::Interactive, kernel, provider, |_| {}, rejected_write,
                    ).await;
                    let event = terminal.try_recv().expect("one terminal event").payload;
                    if thinking && rejected_write == 4 {
                        assert!(matches!(event, TurnFlow::Completed { .. }), "display summary is optional: {event:?}");
                    } else {
                        let TurnFlow::Failed { error, .. } = event else {
                            panic!("thinking={thinking} write={rejected_write}: {event:?}");
                        };
                        assert!(error.contains("Could not persist model output: ") && error.contains("injected acceptance refusal"), "{error}");
                    }
                    assert!(terminal.try_recv().is_none());
                    let blocks = documents.block_snapshots(ctx).unwrap();
                    assert!(!blocks.iter().any(|block| block.status == Status::Running));
                    let output = blocks.iter().find(|block| block.role == Role::Model
                        && block.kind == if thinking { BlockKind::Thinking } else { BlockKind::Text });
                    if rejected_write == 1 {
                        assert!(output.is_none(), "refused insert must not appear");
                    } else {
                        let output = output.expect("accepted partial output must remain");
                        let expected = if rejected_write == 2 { "" }
                            else if thinking { "reasoning must survive hydration" } else { "required output" };
                        assert_eq!(output.content, expected);
                        assert_eq!(output.status, if thinking && rejected_write == 4 { Status::Done } else { Status::Error });
                        if thinking {
                            assert_eq!(output.signature.as_deref(), if rejected_write <= 3 { None } else { Some("signed-reasoning") });
                            assert_eq!(output.summary.is_some(), rejected_write == 5);
                        }
                    }
                }
            }
        }).await;
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_live_tool_pairing_fails_once_without_retry() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("pairing-refusal").await);
                let mut failed = kernel.turn_flows().subscribe("turn.failed");
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                // A duplicate call id makes the live loop's appended history
                // ambiguous. The second completion must never reach the mock.
                let call = || StreamEvent::ToolUse {
                    id: "duplicate_call".into(),
                    name: "nonexistent_tool".into(),
                    input: serde_json::json!({}),
                    signature: None,
                };
                let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![
                    vec![call(), call(), StreamEvent::Done {
                        stop_reason: Some("tool_use".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        extra: None,
                    }],
                ]));
                let (documents, ctx, _) = drive_turn_with(
                    TurnOrigin::Interactive, kernel, provider, |_| {},
                ).await;

                match failed.try_recv().expect("invalid pairing must fail the turn").payload {
                    TurnFlow::Failed { context_id, error, .. } => {
                        assert_eq!(context_id, ctx);
                        assert!(error.contains("duplicate_call"), "{error}");
                    }
                    other => panic!("expected Failed, got {other:?}"),
                }
                assert!(failed.try_recv().is_none(), "exactly one failure event");
                assert!(completed.try_recv().is_none(), "failed turn cannot complete");
                let blocks = documents.block_snapshots(ctx).unwrap();
                let errors: Vec<_> = blocks.iter().filter(|b| {
                    b.kind == BlockKind::Error && b.content.contains("Conversation tool pairing is invalid")
                }).collect();
                assert_eq!(errors.len(), 1, "refusal must leave one visible error");
                assert!(errors[0].content.contains("Failed after 1 attempts"), "{}", errors[0].content);
                assert!(errors[0].content.contains("duplicate_call"), "{}", errors[0].content);
            })
            .await;
    }

    /// An announced turn publishes `Completed` only after the stream ends, and
    /// the event carries the id of the model's text block (the one the OODA Act
    /// will crystallize) — never the seed prompt, never published at spawn.
    #[tokio::test]
    async fn turn_completed_publishes_at_stream_end_with_output_block_id() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("publish-test").await);
                let mut sub = kernel.turn_flows().subscribe("turn.completed");

                // Nothing published before the turn runs.
                assert!(sub.try_recv().is_none(), "no Completed before the turn");

                let (documents, ctx, _player) =
                    drive_one_turn(TurnOrigin::Autonomous, kernel.clone()).await;

                // The stream has fully ended; exactly one Completed is queued.
                let msg = sub
                    .try_recv()
                    .expect("an announced turn publishes Completed at stream end");
                let output_id = match msg.payload {
                    TurnFlow::Completed {
                        context_id,
                        output_block_id,
                        reason,
                        origin,
                        ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(reason, TurnStopReason::EndTurn, "the mock ends its turn");
                        assert_eq!(origin, TurnOrigin::Autonomous);
                        output_block_id.expect("the mock turn produced text → Some(id)")
                    }
                    other => panic!("expected Completed, got {other:?}"),
                };

                // The carried id is the model's text block — not the user seed.
                let snap = documents
                    .get_block_snapshot(ctx, &output_id)
                    .unwrap()
                    .expect("output block exists");
                assert_eq!(snap.role, Role::Model, "Completed points at the MODEL block");
                assert_eq!(snap.kind, BlockKind::Text);
                assert!(
                    snap.content.contains("CDEF"),
                    "the output block carries the model's ABC, not the seed prompt"
                );

                assert!(sub.try_recv().is_none(), "exactly one Completed per turn");
            })
            .await;
    }

    /// Interactive turns publish `Completed` with `origin: Interactive`.
    #[tokio::test]
    async fn interactive_turn_announces_with_interactive_origin() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("publish-test").await);
                let mut sub = kernel.turn_flows().subscribe("turn.completed");

                let (_documents, ctx, _player) =
                    drive_one_turn(TurnOrigin::Interactive, kernel.clone()).await;

                let msg = sub
                    .try_recv()
                    .expect("an interactive turn publishes Completed like any other");
                match msg.payload {
                    TurnFlow::Completed {
                        context_id,
                        origin,
                        reason,
                        output_block_id,
                        ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(
                            origin,
                            TurnOrigin::Interactive,
                            "the origin is what keeps this out of the OODA Act"
                        );
                        assert_eq!(reason, TurnStopReason::EndTurn);
                        assert!(
                            output_block_id.is_some(),
                            "the model wrote text, so the id is carried"
                        );
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }
                assert!(sub.try_recv().is_none(), "exactly one Completed per turn");
            })
            .await;
    }

    /// Soft interrupts publish `Completed` with `Cancelled { immediate: false }`.
    #[tokio::test]
    async fn soft_interrupt_completes_as_a_soft_cancel() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("soft-cancel").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                let mut failed = kernel.turn_flows().subscribe("turn.failed");

                // Arm the soft interrupt before the loop's first look at it:
                // deterministic, and semantically the same check the RPC trips.
                let (_documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Autonomous,
                    kernel.clone(),
                    Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n")),
                    |interrupt| interrupt.soft(),
                )
                .await;

                let msg = completed
                    .try_recv()
                    .expect("a cancelled turn is a Completed, not a Failed");
                match msg.payload {
                    TurnFlow::Completed {
                        context_id, reason, ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(
                            reason,
                            TurnStopReason::Cancelled { immediate: false },
                            "a soft interrupt reports itself as a soft cancel"
                        );
                        assert!(
                            reason.output_is_complete(),
                            "a soft cancel let the model finish its phrase"
                        );
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }
                assert!(
                    failed.try_recv().is_none(),
                    "a cancel must never arrive as a bare-error Failed"
                );
            })
            .await;
    }

    /// Hard interrupts publish `Completed` with `Cancelled { immediate: true }`.
    #[tokio::test]
    async fn hard_interrupt_completes_as_an_immediate_cancel() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("hard-cancel").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                let mut failed = kernel.turn_flows().subscribe("turn.failed");

                let mut events = vec![crate::llm::StreamEvent::TextStart];
                events.extend(
                    (0..64).map(|_| crate::llm::StreamEvent::TextDelta("C".into())),
                );
                events.push(crate::llm::StreamEvent::TextEnd);
                events.push(crate::llm::StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    input_tokens: Some(0),
                    output_tokens: Some(0),
                    extra: None,
                });

                let (_documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Autonomous,
                    kernel.clone(),
                    Provider::Mock(
                        MockClient::new("unused").with_scripted_stream(vec![events]),
                    ),
                    |interrupt| interrupt.hard(),
                )
                .await;

                let msg = completed
                    .try_recv()
                    .expect("a hard-cancelled turn publishes Completed with a cancel reason");
                match msg.payload {
                    TurnFlow::Completed {
                        context_id, reason, ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(
                            reason,
                            TurnStopReason::Cancelled { immediate: true },
                            "a hard interrupt reports itself as an immediate cancel"
                        );
                        assert!(
                            !reason.output_is_complete(),
                            "the stream was severed mid-token — the output is a fragment, \
                             so the beat scheduler must not crystallize it"
                        );
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }
                assert!(
                    failed.try_recv().is_none(),
                    "a cancel is not a failure"
                );
            })
            .await;
    }

    /// A hard cancel that races a hung provider idle timeout still publishes `Cancelled`.
    #[tokio::test(start_paused = true)]
    async fn post_cancel_idle_timeout_with_hung_provider_is_cancelled_not_failed() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("hard-cancel-hang").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                let mut failed = kernel.turn_flows().subscribe("turn.failed");

                // No TextEnd/Done in the script — deliberately: the point is
                // that nothing more ever arrives after these deltas. Long
                // enough that `select!`'s random branch pick almost certainly
                // catches the already-armed hard cancel before the script
                // runs dry on its own (same reasoning as
                // `hard_interrupt_completes_as_an_immediate_cancel` above).
                let mut events = vec![crate::llm::StreamEvent::TextStart];
                events.extend(
                    (0..64).map(|_| crate::llm::StreamEvent::TextDelta("C".into())),
                );

                let (_documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Autonomous,
                    kernel.clone(),
                    Provider::Mock(
                        MockClient::new("unused")
                            .with_scripted_stream(vec![events])
                            .hangs_when_exhausted(),
                    ),
                    |interrupt| interrupt.hard(),
                )
                .await;

                let msg = completed.try_recv().expect(
                    "a hard-cancelled turn with a hung post-cancel drain must still \
                     publish Completed, not silently hang or fail",
                );
                match msg.payload {
                    TurnFlow::Completed {
                        context_id, reason, ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(
                            reason,
                            TurnStopReason::Cancelled { immediate: true },
                            "the hung post-cancel drain must not downgrade the outcome \
                             away from the cancel that was actually requested"
                        );
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }
                assert!(
                    failed.try_recv().is_none(),
                    "a hung post-cancel drain must never publish Failed — the \
                     cancel-is-not-failure contract this file's other test pins for \
                     the clean-confirmation case applies just as much here"
                );
            })
            .await;
    }

    fn text_reply(text: &str) -> Vec<crate::llm::StreamEvent> {
        vec![
            crate::llm::StreamEvent::TextStart,
            crate::llm::StreamEvent::TextDelta(text.into()),
            crate::llm::StreamEvent::TextEnd,
            crate::llm::StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
        ]
    }

    /// The error a provider emits when it cuts a reply for lack of capacity.
    fn cut() -> crate::llm::StreamEvent {
        stream_error(crate::llm::StreamErrorKind::CapacityCut)
    }

    fn stream_error(kind: crate::llm::StreamErrorKind) -> crate::llm::StreamEvent {
        crate::llm::StreamEvent::Error(crate::llm::StreamError::new(kind, "scripted failure"))
    }

    /// Drive an interactive turn over `script` and report how it ended, the
    /// blocks it left, and the message list of each request the provider
    /// received.
    async fn midstream_turn(name: &str, script: Vec<Vec<crate::llm::StreamEvent>>)
        -> (bool, Vec<kaijutsu_types::BlockSnapshot>, Vec<serde_json::Value>)
    {
        let kernel = Arc::new(Kernel::new_ephemeral(name).await);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let (mock, sent) = MockClient::new("unused").with_scripted_stream(script).recording_sent_messages();
        let (documents, ctx, _player) = drive_turn_offering(TurnOrigin::Interactive, kernel.clone(),
            Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
        let ok = completed.try_recv().is_some();
        let requests = sent.lock().iter().map(|m| serde_json::to_value(m).unwrap()).collect();
        (ok, documents.block_snapshots(ctx).unwrap(), requests)
    }

    /// A provider's policy refusal is logged once, clearly, with the request's
    /// shape and none of its text, and it is not sent again.
    #[tokio::test(start_paused = true)]
    async fn a_policy_refusal_is_logged_with_the_request_shape_and_not_sent_again() {
        tokio::task::LocalSet::new().run_until(async {
            let (log, _guard) = crate::test_logs::capture_logs();
            let refusal = crate::llm::StreamEvent::Error(crate::llm::StreamError::new(
                crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "flagged for possible cybersecurity risk"));
            let (ok, _blocks, requests) = midstream_turn("policy-refusal", vec![vec![refusal], text_reply("again")]).await;
            assert!(!ok);
            assert_eq!(requests.len(), 1, "a refusal is not retried");
            let logged = log.text();
            for expected in ["the provider refused the request", "llm.refusal", "cyber_policy", "messages=", "tool_results="] {
                assert!(logged.contains(expected), "{expected} missing from: {logged}");
            }
        }).await;
    }

    /// A cut before any block was written leaves nothing to duplicate, so the
    /// same request goes again.
    #[tokio::test(start_paused = true)]
    async fn a_transient_cut_before_any_block_is_sent_again() {
        tokio::task::LocalSet::new().run_until(async {
            let (ok, blocks, requests) = midstream_turn("cut-retry",
                vec![vec![cut()], text_reply("recovered")]).await;
            assert!(ok, "the second attempt completes the turn");
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0], requests[1], "the retry sends the first attempt's messages");
            assert_eq!(blocks.iter().filter(|b| b.content == "recovered").count(), 1, "{blocks:?}");
            assert!(!blocks.iter().any(|b| b.kind == BlockKind::Error), "a retried cut leaves no error block");
        }).await;
    }

    /// Two retries, as at startup; the third cut fails the turn.
    #[tokio::test(start_paused = true)]
    async fn a_transient_cut_that_keeps_happening_fails_after_the_retries() {
        tokio::task::LocalSet::new().run_until(async {
            let (ok, blocks, requests) = midstream_turn("cut-exhausted",
                vec![vec![cut()], vec![cut()], vec![cut()], text_reply("never")]).await;
            assert!(!ok);
            assert_eq!(requests.len(), 3);
            assert!(blocks.iter().any(|b| b.kind == BlockKind::Error), "{blocks:?}");
        }).await;
    }

    /// Text already written is durable; a second attempt would write it twice.
    #[tokio::test(start_paused = true)]
    async fn a_cut_after_a_block_was_written_is_not_sent_again() {
        tokio::task::LocalSet::new().run_until(async {
            let partial = vec![
                crate::llm::StreamEvent::TextStart,
                crate::llm::StreamEvent::TextDelta("half".into()),
                crate::llm::StreamEvent::TextEnd,
                cut(),
            ];
            let (ok, blocks, requests) = midstream_turn("cut-after-text", vec![partial, text_reply("again")]).await;
            assert!(!ok);
            assert_eq!(requests.len(), 1);
            assert!(!blocks.iter().any(|b| b.content == "again"), "{blocks:?}");
        }).await;
    }

    /// Reasoning already written is durable too; a second attempt would
    /// write it twice.
    #[tokio::test(start_paused = true)]
    async fn a_cut_after_a_thinking_block_was_written_is_not_sent_again() {
        tokio::task::LocalSet::new().run_until(async {
            let partial = vec![
                crate::llm::StreamEvent::ThinkingStart,
                crate::llm::StreamEvent::ThinkingDelta("hmm".into()),
                crate::llm::StreamEvent::ThinkingEnd { signature: None },
                cut(),
            ];
            let (ok, blocks, requests) = midstream_turn("cut-after-thinking", vec![partial, text_reply("again")]).await;
            assert!(!ok);
            assert_eq!(requests.len(), 1);
            assert!(!blocks.iter().any(|b| b.content == "again"), "{blocks:?}");
            assert_eq!(blocks.iter().filter(|b| b.kind == BlockKind::Thinking).count(), 1, "{blocks:?}");
        }).await;
    }

    /// A retried cut is the same step on its next attempt; the next model
    /// call is the next step, on its first.
    #[tokio::test(start_paused = true)]
    async fn a_retried_cut_keeps_its_step_and_raises_the_attempt() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("cut-step").await);
            let tool_round = vec![
                crate::llm::StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(), input: serde_json::json!({}), signature: None },
                crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
            ];
            let (mock, traces) = MockClient::new("unused")
                .with_scripted_stream(vec![vec![cut()], tool_round, text_reply("done")])
                .recording_traces();
            drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
            assert_eq!(*traces.lock(), [(1, 1), (1, 2), (2, 1)]);
        }).await;
    }

    /// The total cap covers a step's first attempt and its retries together.
    #[tokio::test(start_paused = true)]
    async fn a_retried_cut_shares_the_steps_total_deadline() {
        use std::time::Duration;
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("cut-deadline").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
                llm_request_timeout: Duration::from_secs(10),
                llm_idle_timeout: Duration::from_secs(60),
                ..Default::default()
            }));
            let mock = MockClient::new("unused")
                .with_scripted_stream(vec![vec![cut()], vec![]])
                .hangs_when_exhausted();
            let started = tokio::time::Instant::now();
            drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
            let elapsed = started.elapsed();
            assert!(elapsed >= Duration::from_secs(10), "{elapsed:?}");
            assert!(elapsed < Duration::from_millis(10_400),
                "the retry's own cap would end it after the backoff too: {elapsed:?}");
        }).await;
    }

    fn ablate_item() -> gogi_proto::control::Control {
        gogi_proto::control::Control {
            vector: gogi_proto::ContentId::parse(format!("blake3:{}", "a".repeat(64))).unwrap(),
            op: gogi_proto::control::ControlOp::Ablate,
            strength: 1.0,
            layers: Some([(12, 1.0)].into()),
        }
    }

    fn error_text(documents: &SharedBlockStore, ctx: ContextId) -> String {
        documents.block_snapshots(ctx).unwrap().iter()
            .filter(|b| b.kind == BlockKind::Error)
            .map(|b| b.content.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A turn on a council backend sends the context's control list with the
    /// generation, and completes.
    ///
    /// Falsified by a turn that reads no list from the database, which sends
    /// `control: []`.
    #[tokio::test]
    async fn a_turn_on_a_council_backend_sends_the_contexts_control_list() {
        use kaijutsu_council::test_server::{reply, serve, sse};
        tokio::task::LocalSet::new().run_until(async {
            let identity = serde_json::json!({
                "models": [{"model": "mock-model", "aliases": [], "status": "ready", "weight_hash": "w",
                    "tokenizer_hash": "t", "template": "x", "engine": "e",
                    "limits": {"context_tokens": 32768, "decision_context_tokens": 3072, "snapshot_bytes": 1,
                               "contexts_per_decision": 8, "default_timeout_ms": 2000},
                    "capabilities": ["generate", "control_vectors"]}],
                "limits": {"case_bytes": 1000, "choice_options": 26}, "capabilities": []
            });
            let done = serde_json::json!({
                "model": "mock-model", "content": "ok", "reasoning": "", "tool_calls": [], "finish": "end_turn",
                "usage": {"prompt": 5, "kept": 0, "fed": 5, "completion": 1, "reasoning": 0}, "head": null, "seed": 1,
                "snapshots": []
            });
            let token = serde_json::json!({"id": 1, "piece": "ok", "phase": "content", "p": 0.9, "h": 0.1, "n": 1, "tps": 10.0});
            let generation = sse(format!("event: token\ndata: {token}\n\nevent: done\ndata: {done}\n\n"));
            let (base, seen) = serve(vec![reply(200, identity.to_string()), generation]).await;
            let kernel = Arc::new(Kernel::new_ephemeral("council-controls").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let provider = Provider::Council(
                crate::llm::council::Client::new("nagaya", &base, std::time::Duration::from_secs(5)).unwrap(),
            );
            super::usage_tests::drive_turn_seeded(provider, 0, kernel, |db, ctx| {
                db.add_context_control(ctx, &ablate_item()).unwrap();
            }).await;
            assert!(completed.try_recv().is_some(), "the turn completes");
            let seen = seen.lock().unwrap();
            let generation = seen.iter().find(|c| c.path.starts_with("/council/v2/generations")).expect("a generation was sent");
            let body: serde_json::Value = serde_json::from_str(&generation.body).unwrap();
            assert_eq!(body["context"]["control"], serde_json::json!([
                {"vector": format!("blake3:{}", "a".repeat(64)), "op": "ablate", "strength": 1.0, "layers": {"12": 1.0}}
            ]));
        }).await;
    }

    /// A control list on a context whose backend is not council fails the
    /// turn after one request attempt, with the refusal in an error block.
    ///
    /// Falsified by a provider that ignores the list and answers.
    #[tokio::test]
    async fn a_control_list_on_a_provider_that_cannot_apply_it_fails_the_turn() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("controls-refused").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![text_reply("never")])
                .recording_sent_messages();
            let (documents, ctx, _, _) = super::usage_tests::drive_turn_seeded(Provider::Mock(mock), 0, kernel, |db, ctx| {
                db.add_context_control(ctx, &ablate_item()).unwrap();
            }).await;
            assert!(completed.try_recv().is_none(), "the turn fails");
            assert!(sent.lock().is_empty(), "nothing was sent");
            let text = error_text(&documents, ctx);
            assert!(text.contains("cannot apply control vectors") && text.contains("kj context control clear"), "{text}");
        }).await;
    }

    /// A control list that cannot be read fails the turn, naming the row. A
    /// turn that went on without it would run the plain model.
    ///
    /// Falsified by logging the read failure and sending the turn.
    #[tokio::test]
    async fn an_unreadable_control_list_fails_the_turn_and_sends_nothing() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("controls-corrupt").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![text_reply("never")])
                .recording_sent_messages();
            let (documents, ctx, _, _) = super::usage_tests::drive_turn_seeded(Provider::Mock(mock), 0, kernel, |db, ctx| {
                db.add_context_control(ctx, &ablate_item()).unwrap();
                db.conn_for_test_mut()
                    .execute("UPDATE context_controls SET op = 'erase'", [])
                    .unwrap();
            }).await;
            assert!(completed.try_recv().is_none(), "the turn fails");
            assert!(sent.lock().is_empty(), "nothing was sent");
            let text = error_text(&documents, ctx);
            assert!(text.contains("control list") && text.contains("position 0"), "{text}");
        }).await;
    }

    /// A 402 is a permanent refusal: one request goes out, not the startup
    /// retries.
    #[tokio::test]
    async fn an_insufficient_balance_answer_sends_one_request() {
        use kaijutsu_council::test_server::{reply, serve};
        tokio::task::LocalSet::new().run_until(async {
            let body = r#"{"error":{"message":"Insufficient Balance","type":"unknown_error"}}"#;
            let (base, captured) = serve(vec![reply(402, body), reply(402, body), reply(402, body)]).await;
            let kernel = Arc::new(Kernel::new_ephemeral("balance-402").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let provider = Provider::OpenAi(crate::llm::openai::Client::new("local").with_base_url(base));
            let (documents, ctx, _player) = drive_turn_offering(TurnOrigin::Interactive, kernel.clone(),
                provider, |_| {}, 0, vec![], vec![]).await;
            assert!(completed.try_recv().is_none(), "the turn fails");
            assert_eq!(captured.lock().unwrap().len(), 1);
            let blocks = documents.block_snapshots(ctx).unwrap();
            assert!(blocks.iter().any(|b| b.content.contains("insufficient balance")), "{blocks:?}");
        }).await;
    }

    /// Each transient kind is sent again when the attempt wrote no block, and
    /// each permanent kind fails the turn after one request.
    #[tokio::test(start_paused = true)]
    async fn the_error_kind_decides_whether_a_step_is_sent_again() {
        use crate::llm::StreamErrorKind::*;
        tokio::task::LocalSet::new().run_until(async {
            for kind in [Overloaded, RateLimited, ServerError, Timeout, CapacityCut, Transport] {
                let (ok, _blocks, requests) = midstream_turn("kind-transient",
                    vec![vec![stream_error(kind.clone())], text_reply("recovered")]).await;
                assert!(ok, "{kind:?} is sent again and the second attempt completes");
                assert_eq!(requests.len(), 2, "{kind:?}");
            }
            for kind in [
                ContentFilter, Truncated("pause_turn".into()), Auth, InvalidRequest, Billing, Protocol,
                Unknown("x".into()),
            ] {
                let (ok, _blocks, requests) = midstream_turn("kind-permanent",
                    vec![vec![stream_error(kind.clone())], text_reply("again")]).await;
                assert!(!ok, "{kind:?} fails the turn");
                assert_eq!(requests.len(), 1, "{kind:?} is not sent again");
            }
        }).await;
    }

    /// A transient kind after a block was written still fails: the block is
    /// durable and a second attempt would write it twice.
    #[tokio::test(start_paused = true)]
    async fn a_transient_kind_after_a_block_was_written_is_not_sent_again() {
        tokio::task::LocalSet::new().run_until(async {
            let partial = vec![
                crate::llm::StreamEvent::TextStart,
                crate::llm::StreamEvent::TextDelta("half".into()),
                crate::llm::StreamEvent::TextEnd,
                stream_error(crate::llm::StreamErrorKind::Overloaded),
            ];
            let (ok, _blocks, requests) = midstream_turn("overloaded-after-text", vec![partial, text_reply("again")]).await;
            assert!(!ok);
            assert_eq!(requests.len(), 1);
        }).await;
    }

    /// The idle guard's own error is a timeout: a stream that opened and went
    /// quiet is sent again.
    #[tokio::test(start_paused = true)]
    async fn an_idle_stream_is_sent_again() {
        use std::time::Duration;
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("idle-retry").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
                llm_request_timeout: Duration::from_secs(600),
                llm_idle_timeout: Duration::from_secs(5),
                ..Default::default()
            }));
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![vec![], text_reply("recovered")])
                .hangs_when_exhausted()
                .recording_sent_messages();
            drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
            assert!(completed.try_recv().is_some(), "the second attempt completes the turn");
            assert_eq!(sent.lock().len(), 2);
        }).await;
    }

    /// The step's total cap is spent when it fires, so a resend would hit it
    /// at once: the turn fails after one request.
    #[tokio::test(start_paused = true)]
    async fn a_total_timeout_is_not_sent_again() {
        use std::time::Duration;
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("total-timeout").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
                llm_request_timeout: Duration::from_secs(10),
                llm_idle_timeout: Duration::from_secs(60),
                ..Default::default()
            }));
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![vec![], text_reply("never")])
                .hangs_when_exhausted()
                .recording_sent_messages();
            let started = tokio::time::Instant::now();
            drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
            assert!(completed.try_recv().is_none(), "the turn fails");
            assert_eq!(sent.lock().len(), 1);
            assert!(started.elapsed() < Duration::from_millis(10_400), "{:?}", started.elapsed());
        }).await;
    }

    /// Only the errors a provider marks transient are sent again.
    #[tokio::test(start_paused = true)]
    async fn an_unmarked_error_before_any_block_is_not_sent_again() {
        tokio::task::LocalSet::new().run_until(async {
            let (ok, _blocks, requests) = midstream_turn("unmarked-error",
                vec![vec![crate::llm::StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "SSE decode: bad json"))], text_reply("again")]).await;
            assert!(!ok);
            assert_eq!(requests.len(), 1);
        }).await;
    }

    fn done_call(id: &str) -> Vec<crate::llm::StreamEvent> {
        vec![
            crate::llm::StreamEvent::ToolUse { id: id.into(), name: "done".into(),
                input: serde_json::json!({"status": "done", "feedback": "fixed the build"}), signature: None },
            crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
        ]
    }

    /// An autonomous turn in a context offered `done`, as `kj drive` starts one.
    async fn turn_offering_done(name: &str, script: Vec<Vec<crate::llm::StreamEvent>>)
        -> (TurnStopReason, Vec<kaijutsu_types::BlockSnapshot>)
    {
        turn_offering_done_from(TurnOrigin::Autonomous, name, script).await
    }

    async fn turn_offering_done_from(origin: TurnOrigin, name: &str, script: Vec<Vec<crate::llm::StreamEvent>>)
        -> (TurnStopReason, Vec<kaijutsu_types::BlockSnapshot>)
    {
        turn_offering_done_in(crate::KernelMode::Interactive, origin, name, script).await
    }

    async fn turn_offering_done_in(mode: crate::KernelMode, origin: TurnOrigin, name: &str,
        script: Vec<Vec<crate::llm::StreamEvent>>) -> (TurnStopReason, Vec<kaijutsu_types::BlockSnapshot>)
    {
        let kernel = Arc::new(Kernel::new_ephemeral(name).await.with_mode(mode));
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let (documents, ctx, _player) = drive_turn_offering(origin, kernel.clone(),
            Provider::Mock(MockClient::new("unused").with_scripted_stream(script)), |_| {}, 0, vec![done_tool()], vec![]).await;
        let reason = match completed.try_recv().expect("the turn completes once").payload {
            TurnFlow::Completed { reason, .. } => reason,
            other => panic!("expected Completed, got {other:?}"),
        };
        (reason, documents.block_snapshots(ctx).unwrap())
    }

    fn nudges(blocks: &[kaijutsu_types::BlockSnapshot]) -> usize {
        blocks.iter().filter(|b| b.kind == BlockKind::Notification && b.content.contains("call `done`")).count()
    }

    /// A context offered `done` ends its turn by calling it: the call's batch
    /// settles and no further inference runs.
    #[tokio::test]
    async fn done_ends_the_turn_after_its_batch() {
        tokio::task::LocalSet::new().run_until(async {
            let (reason, blocks) = turn_offering_done("done-ends",
                vec![done_call("call_done"), text_reply("SHOULD NOT RUN")]).await;
            assert_eq!(reason, TurnStopReason::EndTurn);
            let result = blocks.iter().find(|b| b.kind == BlockKind::ToolResult).expect("done has a result");
            assert!(!result.is_error, "done succeeded: {}", result.content);
            assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "no inference after done");
            assert_eq!(nudges(&blocks), 0);
        }).await;
    }

    /// Text with no tool call does not end an autonomous turn that was
    /// offered `done`. The kernel asks for a tool call or `done`, and a model that
    /// then calls it ends there.
    #[tokio::test]
    async fn text_without_done_is_nudged_and_done_then_ends_the_turn() {
        tokio::task::LocalSet::new().run_until(async {
            let (reason, blocks) = turn_offering_done("done-nudge",
                vec![text_reply("Next I'll run the tests."), done_call("call_done"), text_reply("SHOULD NOT RUN")]).await;
            assert_eq!(reason, TurnStopReason::EndTurn);
            assert_eq!(nudges(&blocks), 1, "one text-only reply, one nudge");
            let nudge = blocks.iter().find(|b| b.kind == BlockKind::Notification).unwrap();
            assert_eq!(nudge.role, Role::System, "a kernel fact, not model text");
            assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")));
        }).await;
    }

    /// In the `SystemMessagesTool` form the nudge is a `get_system_messages`
    /// call joined to the text-only reply and a result holding the notice, as
    /// the request sends it and as the next turn rehydrates it. The log keeps
    /// the notice as a kernel instruction; only the rendering is a call.
    #[tokio::test]
    async fn the_nudge_in_the_tool_form_is_a_get_system_messages_call() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("nudge-tool-form").await);
            let system_messages = ToolDefinition { name: SYSTEM_MESSAGES_TOOL.into(),
                description: "runtime messages".into(), input_schema: serde_json::json!({"type": "object", "properties": {}}) };
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![text_reply("Next I'll run the tests."), done_call("call_done")])
                .recording_sent_messages();
            let (documents, ctx, _player) = drive_turn_offering(TurnOrigin::Autonomous, kernel.clone(),
                Provider::Mock(mock), |_| {}, 0, vec![done_tool(), system_messages], vec![]).await;
            let sent = sent.lock();
            assert_eq!(sent.len(), 2, "the nudge continued the turn once");
            let request = serde_json::to_value(&sent[1]).unwrap();
            let n = sent[1].len();
            let LlmMessage { role: crate::LlmRole::Assistant, content: crate::llm::MessageContent::Blocks(reply), .. } = &sent[1][n - 2] else {
                panic!("the call joins the reply: {request}");
            };
            assert!(matches!(&reply[..], [crate::llm::ContentBlock::Text { text }, crate::llm::ContentBlock::ToolUse { name, input, .. }]
                if text == "Next I'll run the tests." && name == SYSTEM_MESSAGES_TOOL && *input == serde_json::json!({})), "{request}");
            let LlmMessage { role: crate::LlmRole::User, content: crate::llm::MessageContent::Blocks(result), .. } = &sent[1][n - 1] else {
                panic!("a result answers the call: {request}");
            };
            let [crate::llm::ContentBlock::ToolResult { content, is_error: false, .. }] = &result[..] else { panic!("{request}") };
            let body: serde_json::Value = serde_json::from_str(content).unwrap();
            assert_eq!(body["messages"][0]["from"], "kaijutsu", "{content}");
            assert!(body["messages"][0]["text"].as_str().unwrap().starts_with("You replied without a tool call"), "{content}");
            assert!(!content.contains(": "), "compact JSON: {content}");

            let blocks = documents.block_snapshots(ctx).unwrap();
            assert!(blocks.iter().any(crate::llm::hydrate::is_kernel_instruction), "the notice is a kernel instruction");
            assert!(!blocks.iter().any(|b| b.tool_name.as_deref() == Some(SYSTEM_MESSAGES_TOOL)), "no call in the log");
            let rehydrated = crate::llm::hydrate_in_form(&blocks, InstructionForm::SystemMessagesTool);
            assert_eq!(serde_json::to_value(&rehydrated[..n]).unwrap(), request, "live and rehydrated differ");
        }).await;
    }

    /// A turn a person prompted ends on a text-only reply even when `done` is
    /// offered: the person reads the reply and answers it. `done` still ends
    /// such a turn when the model calls it.
    #[tokio::test]
    async fn an_interactive_turn_ends_on_text_without_a_nudge() {
        tokio::task::LocalSet::new().run_until(async {
            let (reason, blocks) = turn_offering_done_from(TurnOrigin::Interactive, "done-interactive",
                vec![text_reply("Which branch should I use?"), text_reply("SHOULD NOT RUN")]).await;
            assert_eq!(reason, TurnStopReason::EndTurn);
            assert_eq!(nudges(&blocks), 0, "no nudge on a prompted turn");
            assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "the text reply ended the turn");

            let (reason, blocks) = turn_offering_done_from(TurnOrigin::Interactive, "done-interactive-call",
                vec![done_call("call_done"), text_reply("SHOULD NOT RUN")]).await;
            assert_eq!(reason, TurnStopReason::EndTurn);
            assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "done ended the turn");
        }).await;
    }

    /// A headless kernel asks for `done` in a prompted turn too: nobody
    /// answers a text-only reply, so it is narration, not an ending.
    #[tokio::test]
    async fn a_headless_kernel_nudges_a_prompted_turn() {
        tokio::task::LocalSet::new().run_until(async {
            let (reason, blocks) = turn_offering_done_in(crate::KernelMode::Headless, TurnOrigin::Interactive,
                "done-headless", vec![text_reply("Next I'll run the tests."), done_call("call_done"),
                    text_reply("SHOULD NOT RUN")]).await;
            assert_eq!(reason, TurnStopReason::EndTurn);
            assert_eq!(nudges(&blocks), 1, "one text-only reply, one nudge");
            assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "done ended the turn");
        }).await;
    }

    /// A `done` in a batch where another call failed does not end the turn:
    /// the model reads the failure before it can finish.
    #[tokio::test]
    async fn done_beside_a_failed_call_does_not_end_the_turn() {
        tokio::task::LocalSet::new().run_until(async {
            let batch = vec![
                crate::llm::StreamEvent::ToolUse { id: "c1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
                crate::llm::StreamEvent::ToolUse { id: "c2".into(), name: "done".into(),
                    input: serde_json::json!({"status": "done", "feedback": "all good"}), signature: None },
                crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
            ];
            let (reason, blocks) = turn_offering_done("done-beside-failure",
                vec![batch, text_reply("the other call failed; looking"), done_call("c3")]).await;
            assert_eq!(reason, TurnStopReason::EndTurn);
            assert!(blocks.iter().any(|b| b.content.contains("the other call failed; looking")),
                "the turn continued past the batch with a failed call");
            assert_eq!(nudges(&blocks), 1, "the text-only reply after it was nudged, then done ended the turn");
        }).await;
    }

    /// The nudge is bounded: after `MAX_DONE_NUDGES` the next text-only reply
    /// ends the turn, so a model that never calls `done` cannot spin.
    #[tokio::test]
    async fn done_nudges_are_bounded() {
        tokio::task::LocalSet::new().run_until(async {
            let script = (0..=MAX_DONE_NUDGES + 1).map(|n| text_reply(&format!("reply {n}"))).collect();
            let (reason, blocks) = turn_offering_done("done-bounded", script).await;
            assert_eq!(reason, TurnStopReason::EndTurn);
            assert_eq!(nudges(&blocks), MAX_DONE_NUDGES as usize);
            assert!(blocks.iter().any(|b| b.content.contains(&format!("reply {MAX_DONE_NUDGES}"))), "the final reply ran");
            assert!(!blocks.iter().any(|b| b.content.contains(&format!("reply {}", MAX_DONE_NUDGES + 1))),
                "the turn ended at the reply after the last nudge");
        }).await;
    }

    /// A relative path and its absolute spelling name one file; only the file
    /// tools' writes are keyed.
    #[test]
    fn written_file_keys_file_tool_writes_by_absolute_path() {
        let cwd = std::path::Path::new("/app");
        let rel = serde_json::json!({"path": "x.c"});
        let abs = serde_json::json!({"path": "/app/x.c"});
        assert_eq!(written_file("edit", &rel, Some(cwd)), written_file("write", &abs, Some(cwd)));
        assert_eq!(written_file("read", &abs, Some(cwd)), None);
        assert_eq!(written_file("edit", &serde_json::json!({}), Some(cwd)), None);
    }

    /// `./x.c` and `x.c` name the same file, so a `.` segment must not make
    /// two writes to one path run side by side.
    #[test]
    fn written_file_keys_a_dot_segment_with_its_plain_spelling() {
        let cwd = std::path::Path::new("/app");
        let plain = serde_json::json!({"path": "sub/x.c"});
        let dotted = serde_json::json!({"path": "./sub/x.c"});
        let abs_dotted = serde_json::json!({"path": "/app/./sub/x.c"});
        assert_eq!(written_file("edit", &dotted, Some(cwd)), written_file("edit", &plain, Some(cwd)));
        assert_eq!(written_file("edit", &abs_dotted, Some(cwd)), written_file("edit", &plain, Some(cwd)));
    }

    /// An `edit` tool that records when each call starts and ends.
    struct RecordingFileServer {
        id: crate::mcp::InstanceId,
        log: Arc<parking_lot::Mutex<Vec<String>>>,
        notif_tx: tokio::sync::broadcast::Sender<crate::mcp::server_like::ServerNotification>,
    }

    #[async_trait::async_trait]
    impl crate::mcp::server_like::McpServerLike for RecordingFileServer {
        fn instance_id(&self) -> &crate::mcp::InstanceId { &self.id }
        async fn list_tools(&self, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
            Ok(vec![crate::mcp::KernelTool { instance: self.id.clone(), name: "edit".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, params: crate::mcp::KernelCallParams, _ctx: &crate::mcp::CallContext,
            _cancel: tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<crate::mcp::KernelToolResult>
        {
            let tag = params.arguments["tag"].as_str().unwrap().to_string();
            self.log.lock().push(format!("start {tag}"));
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            self.log.lock().push(format!("end {tag}"));
            Ok(crate::mcp::KernelToolResult::text("edited"))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::server_like::ServerNotification> {
            self.notif_tx.subscribe()
        }
    }

    /// Calls in one batch that write the same file run in call order: run
    /// together, the second edit read a file the first was still changing.
    /// Calls on other files still run alongside them.
    #[tokio::test]
    async fn same_file_edits_in_one_batch_run_in_call_order() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("same-file-edits").await);
            let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let (notif_tx, _) = tokio::sync::broadcast::channel(1);
            let id = crate::mcp::InstanceId::new("rec.file");
            kernel.broker().register(Arc::new(RecordingFileServer { id: id.clone(), log: log.clone(), notif_tx }),
                crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
            let edit = |call: &str, path: &str, tag: &str| crate::llm::StreamEvent::ToolUse { id: call.into(), name: "edit".into(),
                input: serde_json::json!({"path": path, "tag": tag}), signature: None };
            let batch = vec![
                edit("c1", "/app/x.c", "x1"), edit("c2", "/app/x.c", "x2"), edit("c3", "/app/y.c", "y1"),
                crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
            ];
            let tools = vec![ToolDefinition { name: "edit".into(), description: String::new(), input_schema: serde_json::json!({"type": "object"}) }];
            drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(MockClient::new("unused")
                .with_scripted_stream(vec![batch, text_reply("edited both")])), |_| {}, 0, tools, vec![id]).await;
            let log = log.lock().clone();
            let at = |event: &str| log.iter().position(|e| e == event).unwrap_or_else(|| panic!("{event} missing: {log:?}"));
            assert!(at("end x1") < at("start x2"), "the second edit on x.c waits for the first: {log:?}");
            assert!(at("start y1") < at("end x1"), "an edit on another file runs alongside: {log:?}");
        }).await;
    }

    /// A second file backend also exposing `edit` qualifies the visible name
    /// to `instance__edit`. The same-file ordering still applies: the binding
    /// resolves the qualified name back to the real `edit` tool, so two writes
    /// to one file on one backend serialize even though the model called them
    /// by their qualified names.
    #[tokio::test]
    async fn same_file_edits_run_in_call_order_under_a_qualified_name() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("qualified-edits").await);
            let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let mk = |name: &str| {
                let (notif_tx, _) = tokio::sync::broadcast::channel(1);
                let id = crate::mcp::InstanceId::new(name);
                let server = Arc::new(RecordingFileServer { id: id.clone(), log: log.clone(), notif_tx });
                (id, server)
            };
            let (id_a, a) = mk("rec.a");
            let (id_b, b) = mk("rec.b");
            kernel.broker().register(a, crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
            kernel.broker().register(b, crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
            // Both expose `edit`, so the roster qualifies each by instance.
            let edit = |call: &str, backend: &str, path: &str, tag: &str| crate::llm::StreamEvent::ToolUse {
                id: call.into(), name: format!("{backend}__edit"), input: serde_json::json!({"path": path, "tag": tag}), signature: None };
            let batch = vec![
                edit("c1", "rec_a", "/app/x.c", "x1"), edit("c2", "rec_a", "/app/x.c", "x2"),
                crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
            ];
            drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(MockClient::new("unused")
                .with_scripted_stream(vec![batch, text_reply("edited both")])), |_| {}, 0, vec![], vec![id_a.clone(), id_b.clone()]).await;
            let log = log.lock().clone();
            let at = |event: &str| log.iter().position(|e| e == event).unwrap_or_else(|| panic!("{event} missing: {log:?}"));
            assert!(at("end x1") < at("start x2"), "the qualified second edit on x.c waits for the first: {log:?}");
        }).await;
    }

    /// The turn future is bounded by `TURN_FUTURE_MAX_BYTES`, which
    /// `drive_turn_offering` asserts on every turn it drives. One turn here
    /// reports the measured size, so a failure names the bound to revisit.
    #[tokio::test]
    async fn a_turn_future_stays_small() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("turn-size").await);
            drive_one_turn(TurnOrigin::Interactive, kernel).await;
        }).await;
    }

    /// A context not offered `done` keeps the ordinary ending: its first
    /// text-only reply ends the turn with no nudge.
    #[tokio::test]
    async fn a_context_without_done_ends_on_text() {
        tokio::task::LocalSet::new().run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("no-done").await);
            let (documents, ctx, _) = drive_turn_with(TurnOrigin::Interactive, kernel,
                Provider::Mock(MockClient::new("unused").with_scripted_stream(vec![text_reply("all set"), text_reply("SHOULD NOT RUN")])),
                |_| {}).await;
            let blocks = documents.block_snapshots(ctx).unwrap();
            assert_eq!(nudges(&blocks), 0);
            assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")));
        }).await;
    }

    /// One truncated inference in the middle of a turn, exactly as the
    /// benchmark recorded it: reasoning spent the whole output ceiling, the
    /// provider stopped with `length`, and nothing had run yet. The turn must
    /// carry on — a driven worker has nobody to say "continue" — and the model
    /// must be told why its own output stops mid-thought.
    #[tokio::test]
    async fn output_ceiling_continues_the_turn_with_a_notice() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("ceiling-continue").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");

                let truncated = vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("X:1\nK:C\nCD".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("length".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(1024),
                        extra: None,
                    },
                ];
                let tool = vec![
                    crate::llm::StreamEvent::ToolUse {
                        id: "call_after_notice".into(),
                        name: "nonexistent_tool".into(),
                        input: serde_json::json!({}),
                        signature: None,
                    },
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("tool_use".into()),
                        input_tokens: Some(20),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ];
                let finish = vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("EFGA|".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(30),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ];

                let (documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Interactive,
                    kernel.clone(),
                    Provider::Mock(
                        MockClient::new("unused")
                            .with_scripted_stream(vec![truncated, tool, finish]),
                    ),
                    |_| {},
                )
                .await;

                let msg = completed.try_recv().expect("the turn completes once");
                match msg.payload {
                    TurnFlow::Completed {
                        context_id, reason, ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(
                            reason,
                            TurnStopReason::EndTurn,
                            "the turn ended where the model ended it, not at the ceiling"
                        );
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }

                let blocks = documents.block_snapshots(ctx).unwrap();
                let notices: Vec<_> = blocks
                    .iter()
                    .filter(|b| b.kind == BlockKind::Notification)
                    .collect();
                assert_eq!(notices.len(), 1, "one ceiling stop, one notice");
                assert_eq!(notices[0].role, Role::System, "a kernel fact, not model text");
                assert!(
                    notices[0]
                        .content
                        .contains("stopped at the output limit of 1024 tokens"),
                    "{}",
                    notices[0].content
                );
                assert!(
                    notices[0].content.contains("Continue from where you stopped"),
                    "{}",
                    notices[0].content
                );
                assert!(notices[0].content.contains("Use a tool only if"), "{}", notices[0].content);
                assert!(
                    blocks.iter().any(|b| b.content.contains("EFGA|")),
                    "the continuation's output is in the context"
                );
            })
            .await;
    }

    /// The continuation budget is bounded. A model that spends every ceiling on
    /// reasoning would otherwise burn `max_tokens` per inference until the
    /// iteration cap, so the turn gives up after
    /// `MAX_OUTPUT_CEILING_CONTINUATIONS` notices and reports the provider's own
    /// reason — a turn cut off at the output ceiling must not read as one the
    /// model chose to end.
    #[tokio::test]
    async fn repeated_output_ceilings_end_the_turn_with_max_tokens() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("max-tokens").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");

                let truncated = || {
                    vec![
                        crate::llm::StreamEvent::TextStart,
                        crate::llm::StreamEvent::TextDelta("X:1\nK:C\nCD".into()),
                        crate::llm::StreamEvent::TextEnd,
                        crate::llm::StreamEvent::Done {
                            stop_reason: Some("max_tokens".into()),
                            input_tokens: Some(10),
                            output_tokens: Some(1024),
                            extra: None,
                        },
                    ]
                };
                let script: Vec<_> = (0..MAX_OUTPUT_CEILING_CONTINUATIONS + 1)
                    .map(|_| truncated())
                    .collect();

                let (documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Interactive,
                    kernel.clone(),
                    Provider::Mock(MockClient::new("unused").with_scripted_stream(script)),
                    |_| {},
                )
                .await;

                let msg = completed.try_recv().expect("a truncated turn still completes");
                match msg.payload {
                    TurnFlow::Completed {
                        context_id, reason, ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(reason, TurnStopReason::MaxTokens);
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }

                let notices = documents
                    .block_snapshots(ctx)
                    .unwrap()
                    .iter()
                    .filter(|b| b.kind == BlockKind::Notification)
                    .count();
                assert_eq!(
                    notices, 3,
                    "three notices, then the fourth ceiling stop ends the turn"
                );
            })
            .await;
    }

    /// A pending soft interrupt ends the turn at a ceiling stop, and leaves no
    /// notice behind: a durable "continue from where you stopped" for an
    /// inference that never ran would instruct the *next* turn instead. The
    /// script holds one inference, so a continuation would also panic the mock.
    #[tokio::test(start_paused = true)]
    async fn an_interrupt_at_a_ceiling_stop_leaves_no_notice() {
        use std::time::Duration;
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("ceiling-interrupt").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                let events = vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("half a plan".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("length".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(1024),
                        extra: None,
                    },
                ];
                let provider = Provider::Mock(
                    MockClient::new("unused")
                        .with_scripted_stream(vec![events])
                        .with_event_delay(Duration::from_millis(10)),
                );
                let (documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Interactive,
                    kernel.clone(),
                    provider,
                    |interrupt| {
                        // Land the request while the first inference streams,
                        // after the loop's own soft-interrupt check has passed.
                        let interrupt = interrupt.clone();
                        tokio::task::spawn_local(async move {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            interrupt.soft();
                        });
                    },
                )
                .await;

                match completed.try_recv().expect("the turn completes").payload {
                    TurnFlow::Completed { reason, .. } => assert_eq!(
                        reason,
                        TurnStopReason::Cancelled { immediate: false },
                        "the interrupt names the ending it caused"
                    ),
                    other => panic!("expected Completed, got {other:?}"),
                }
                assert!(
                    !documents
                        .block_snapshots(ctx)
                        .unwrap()
                        .iter()
                        .any(|b| b.kind == BlockKind::Notification && b.content.contains("output limit")),
                    "no notice for an inference that never ran"
                );
            })
            .await;
    }

    /// What the provider is handed on the continuation, for each shape a
    /// truncated response can take. A lone Reasoning block is not an assistant
    /// turn and neither is an empty one; the hydrator drops both
    /// (`llm/hydrate.rs`, `flush_assistant`), so sending either live would put
    /// a message on the wire that no later hydration could reproduce — and
    /// reasoning-only is the shape the benchmark actually produced.
    #[tokio::test]
    async fn the_continuation_request_carries_no_reasoning_only_or_empty_assistant() {
        use crate::llm::{MessageContent, Role as LlmRole};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let thinking = || {
                    vec![
                        crate::llm::StreamEvent::ThinkingStart,
                        crate::llm::StreamEvent::ThinkingDelta("long reasoning".into()),
                        crate::llm::StreamEvent::ThinkingEnd {
                            signature: Some("signed".into()),
                        },
                    ]
                };
                let text = || {
                    vec![
                        crate::llm::StreamEvent::TextStart,
                        crate::llm::StreamEvent::TextDelta("half a plan".into()),
                        crate::llm::StreamEvent::TextEnd,
                    ]
                };
                let cases: Vec<(&str, Vec<crate::llm::StreamEvent>, bool)> = vec![
                    ("text only", text(), true),
                    ("text and signed reasoning", [thinking(), text()].concat(), true),
                    ("signed reasoning only", thinking(), false),
                    ("nothing at all", Vec::new(), false),
                ];

                for (shape, prefix, expect_assistant) in cases {
                    let kernel = Arc::new(Kernel::new_ephemeral("continuation-shape").await);
                    let mut truncated = prefix;
                    truncated.push(crate::llm::StreamEvent::Done {
                        stop_reason: Some("length".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(1024),
                        extra: None,
                    });
                    let finish = vec![
                        crate::llm::StreamEvent::TextStart,
                        crate::llm::StreamEvent::TextDelta("finished".into()),
                        crate::llm::StreamEvent::TextEnd,
                        crate::llm::StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(20),
                            output_tokens: Some(5),
                            extra: None,
                        },
                    ];
                    let (mock, sent) = MockClient::new("unused")
                        .with_scripted_stream(vec![truncated, finish])
                        .recording_sent_messages();
                    let (documents, ctx, _player) = drive_turn_with(
                        TurnOrigin::Interactive,
                        kernel.clone(),
                        Provider::Mock(mock),
                        |_| {},
                    )
                    .await;

                    let sent = sent.lock();
                    assert_eq!(sent.len(), 2, "{shape}: the turn continued once");
                    let request = &sent[1];
                    for (index, message) in request.iter().enumerate() {
                        if message.role != LlmRole::Assistant {
                            continue;
                        }
                        match &message.content {
                            MessageContent::Text(text) => {
                                assert!(!text.trim().is_empty(), "{shape}: empty assistant text")
                            }
                            MessageContent::Blocks(blocks) => {
                                assert!(
                                    !blocks.is_empty(),
                                    "{shape}: assistant message {index} has no content"
                                );
                                assert!(
                                    blocks.iter().any(|block| !matches!(
                                        block,
                                        crate::llm::ContentBlock::Reasoning { .. }
                                    )),
                                    "{shape}: assistant message {index} is reasoning only"
                                );
                                assert!(
                                    !blocks.iter().any(|block| matches!(
                                        block,
                                        crate::llm::ContentBlock::Text { text } if text.trim().is_empty()
                                    )),
                                    "{shape}: assistant message {index} carries empty text"
                                );
                            }
                        }
                    }
                    assert_eq!(
                        request.iter().any(|m| m.role == LlmRole::Assistant),
                        expect_assistant,
                        "{shape}: assistant replay"
                    );
                    let last = request.last().expect("the notice is the last message");
                    assert_eq!(last.role, LlmRole::System, "a kernel instruction, not a user message");
                    assert!(
                        last.as_text()
                            .unwrap_or_default()
                            .contains("stopped at the output limit"),
                        "{shape}: {last:?}"
                    );

                    // Live and rehydrated must serialize the same way: the
                    // next turn rebuilds this conversation from the block log.
                    let blocks = documents.block_snapshots(ctx).unwrap();
                    let rehydrated = crate::llm::hydrate_from_blocks(&blocks);
                    let live = serde_json::to_value(request).unwrap();
                    let replayed =
                        serde_json::to_value(&rehydrated[..request.len()]).unwrap();
                    assert_eq!(live, replayed, "{shape}: live and rehydrated differ");
                }
            })
            .await;
    }

    /// The raw arguments the benchmark recorded: a `write` call whose JSON was
    /// cut off mid-string. The turn must not fail — the model only learns its
    /// call was cut off if it gets a tool result saying so.
    const TRUNCATED_ARGUMENTS: &str = "{\"path\": \"/app/solve.py\", \"content\": \"import re";

    fn truncated_write_call() -> crate::llm::StreamEvent {
        crate::llm::StreamEvent::ToolUseInvalid {
            id: "call_truncated".into(),
            name: "write".into(),
            arguments: TRUNCATED_ARGUMENTS.into(),
            error: "EOF while parsing a string at line 1 column 7174".into(),
        }
    }

    #[tokio::test]
    async fn truncated_tool_arguments_answer_the_model_and_keep_the_turn() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("truncated-arguments").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                let mut failed = kernel.turn_flows().subscribe("turn.failed");

                let cut_off = vec![
                    truncated_write_call(),
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("tool_use".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(1024),
                        extra: None,
                    },
                ];
                let retry = vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("writing it in pieces".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(20),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ];

                let (documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Interactive,
                    kernel.clone(),
                    Provider::Mock(
                        MockClient::new("unused").with_scripted_stream(vec![cut_off, retry]),
                    ),
                    |_| {},
                )
                .await;

                assert!(failed.try_recv().is_none(), "a cut-off call is not a failed turn");
                match completed.try_recv().expect("the turn completes").payload {
                    TurnFlow::Completed { reason, .. } => {
                        assert_eq!(reason, TurnStopReason::EndTurn)
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }

                let blocks = documents.block_snapshots(ctx).unwrap();
                let call = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::ToolCall)
                    .expect("the call the model made is recorded");
                assert_eq!(call.tool_name.as_deref(), Some("write"));
                assert_eq!(
                    call.status,
                    Status::Error,
                    "the call block settles like any other answered call"
                );
                assert!(
                    call.tool_input.as_deref().unwrap_or_default().contains("import re"),
                    "the raw arguments are preserved: {:?}",
                    call.tool_input
                );
                let result = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::ToolResult)
                    .expect("the call is answered");
                assert!(result.is_error, "the model must see this as an error");
                assert!(
                    result.content.contains("did not parse")
                        && result.content.contains("47 bytes")
                        && result.content.contains("line 1 column 7174"),
                    "{}",
                    result.content
                );
                assert!(
                    result.content.contains("smaller pieces"),
                    "the result says what to do next: {}",
                    result.content
                );
                assert!(
                    blocks.iter().any(|b| b.content.contains("writing it in pieces")),
                    "the loop went on to another inference"
                );
            })
            .await;
    }

    /// A cut-off call and a `length` stop are one event, not two. The tool
    /// result already says the output limit ended the call, so the ceiling
    /// notice must not repeat it.
    #[tokio::test]
    async fn a_cut_off_call_with_a_length_stop_sends_one_message() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("one-message").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");

                let cut_off = vec![
                    truncated_write_call(),
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("length".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(1024),
                        extra: None,
                    },
                ];
                let retry = vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("writing it in pieces".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(20),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ];

                let (documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Interactive,
                    kernel.clone(),
                    Provider::Mock(
                        MockClient::new("unused").with_scripted_stream(vec![cut_off, retry]),
                    ),
                    |_| {},
                )
                .await;

                match completed.try_recv().expect("the turn completes").payload {
                    TurnFlow::Completed { reason, .. } => {
                        assert_eq!(reason, TurnStopReason::EndTurn)
                    }
                    other => panic!("expected Completed, got {other:?}"),
                }

                let blocks = documents.block_snapshots(ctx).unwrap();
                assert!(
                    !blocks.iter().any(|b| b.kind == BlockKind::Notification),
                    "the tool result is the one message about the cut-off"
                );
                assert_eq!(
                    blocks.iter().filter(|b| b.kind == BlockKind::ToolResult).count(),
                    1,
                    "one call, one answer"
                );
            })
            .await;
    }

    /// A cut-off call alone and beside a call that parsed, in either stream
    /// order, and two calls that parsed. The request after them carries the
    /// calls and their answers in the order the provider sent the calls, and
    /// hydration from the block log rebuilds exactly that request, so the
    /// prompt cache holds across turns.
    #[tokio::test]
    async fn a_cut_off_call_keeps_its_stream_order_live_and_hydrated() {
        use crate::llm::{ContentBlock, MessageContent};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let parsed = || crate::llm::StreamEvent::ToolUse {
                    id: "call_parsed".into(),
                    name: "missing_tool".into(),
                    input: serde_json::json!({}),
                    signature: None,
                };
                let cases: Vec<(&str, Vec<crate::llm::StreamEvent>, Vec<&str>)> = vec![
                    ("cut off alone", vec![truncated_write_call()], vec!["call_truncated"]),
                    ("cut off first", vec![truncated_write_call(), parsed()],
                        vec!["call_truncated", "call_parsed"]),
                    ("cut off last", vec![parsed(), truncated_write_call()],
                        vec!["call_parsed", "call_truncated"]),
                    ("two parsed", vec![parsed(), crate::llm::StreamEvent::ToolUse {
                        id: "call_second".into(),
                        name: "missing_tool".into(),
                        input: serde_json::json!({}),
                        signature: None,
                    }], vec!["call_parsed", "call_second"]),
                ];
                for (shape, mut calls, order) in cases {
                    let kernel = Arc::new(Kernel::new_ephemeral("cut-off-order").await);
                    let mut completed = kernel.turn_flows().subscribe("turn.completed");
                    calls.push(crate::llm::StreamEvent::Done {
                        stop_reason: Some("length".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(1024),
                        extra: None,
                    });
                    let finish = vec![
                        crate::llm::StreamEvent::TextStart,
                        crate::llm::StreamEvent::TextDelta("retrying".into()),
                        crate::llm::StreamEvent::TextEnd,
                        crate::llm::StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(20),
                            output_tokens: Some(5),
                            extra: None,
                        },
                    ];
                    let (mock, sent) = MockClient::new("unused")
                        .with_scripted_stream(vec![calls, finish])
                        .recording_sent_messages();
                    let (documents, ctx, _player) = drive_turn_with(
                        TurnOrigin::Interactive,
                        kernel.clone(),
                        Provider::Mock(mock),
                        |_| {},
                    )
                    .await;
                    match completed.try_recv().expect("the turn completes").payload {
                        TurnFlow::Completed { reason, .. } => {
                            assert_eq!(reason, TurnStopReason::EndTurn, "{shape}")
                        }
                        other => panic!("{shape}: expected Completed, got {other:?}"),
                    }

                    let ids = |messages: &[crate::llm::Message], results: bool| -> Vec<String> {
                        messages
                            .iter()
                            .filter_map(|m| match &m.content {
                                MessageContent::Blocks(blocks) => Some(blocks),
                                MessageContent::Text(_) => None,
                            })
                            .flatten()
                            .filter_map(|b| match b {
                                ContentBlock::ToolUse { id, .. } if !results => Some(id.clone()),
                                ContentBlock::ToolResult { tool_use_id, .. } if results => {
                                    Some(tool_use_id.clone())
                                }
                                _ => None,
                            })
                            .collect()
                    };
                    let sent = sent.lock();
                    assert_eq!(sent.len(), 2, "{shape}: one inference after the calls");
                    let request = &sent[1];
                    assert_eq!(ids(request, false), order, "{shape}: calls in stream order");
                    assert_eq!(ids(request, true), order, "{shape}: answers in stream order");

                    let blocks = documents.block_snapshots(ctx).unwrap();
                    let rehydrated = crate::llm::hydrate_from_blocks(&blocks);
                    assert_eq!(ids(&rehydrated, false), order, "{shape}: hydrated call order");
                    assert_eq!(ids(&rehydrated, true), order, "{shape}: hydrated answer order");
                    let live = serde_json::to_value(request).unwrap();
                    let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
                    assert_eq!(live, replayed, "{shape}: live and rehydrated differ");
                }
            })
            .await;
    }

    /// A reply that interleaves thinking and text before a tool call goes
    /// back as the provider sent it: each block in stream order, each text
    /// block on its own. The live request after the call and hydration from
    /// the block log carry the same assistant message.
    ///
    /// Falsified by reasoning hoisted ahead of the text, two text blocks
    /// joined into one, or a live request that differs from the rehydrated one.
    #[tokio::test]
    async fn an_interleaved_reply_keeps_its_order_live_and_hydrated() {
        use crate::llm::{ContentBlock, MessageContent, Role as LlmRole, StreamEvent as E};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("interleaved-order").await);
                let thought = |text: &str, sig: &str| [
                    E::ThinkingStart,
                    E::ThinkingDelta(text.into()),
                    E::ThinkingEnd { signature: Some(sig.into()) },
                ];
                let said = |text: &str| [E::TextStart, E::TextDelta(text.into()), E::TextEnd];
                let mut reply: Vec<E> = Vec::new();
                reply.extend(thought("first thought", "sig-1"));
                reply.extend(said("first words"));
                reply.extend(thought("second thought", "sig-2"));
                reply.extend(said("second words"));
                reply.push(E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None });
                reply.push(E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None });
                let mut finish: Vec<E> = said("finished").into();
                finish.push(E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None });
                let (mock, sent) = MockClient::new("unused")
                    .with_scripted_stream(vec![reply, finish])
                    .recording_sent_messages();
                let (documents, ctx, _player) =
                    drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;

                let sent = sent.lock();
                assert_eq!(sent.len(), 2, "one inference after the call");
                let request = &sent[1];
                let assistant = request.iter().find(|m| m.role == LlmRole::Assistant).expect("the reply is replayed");
                let MessageContent::Blocks(blocks) = &assistant.content else { panic!("{assistant:?}") };
                let shape: Vec<String> = blocks.iter().map(|b| match b {
                    ContentBlock::Reasoning { text, .. } => format!("reasoning:{text}"),
                    ContentBlock::Text { text } => format!("text:{text}"),
                    ContentBlock::ToolUse { id, .. } => format!("call:{id}"),
                    other => format!("{other:?}"),
                }).collect();
                assert_eq!(shape, [
                    "reasoning:first thought", "text:first words",
                    "reasoning:second thought", "text:second words", "call:call_1",
                ]);

                let rehydrated = crate::llm::hydrate_from_blocks(&documents.block_snapshots(ctx).unwrap());
                let live = serde_json::to_value(request).unwrap();
                let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
                assert_eq!(live, replayed, "live and rehydrated differ");
            })
            .await;
    }

    /// A reply with a hosted web search goes back as the provider sent it:
    /// text, the provider's call and result, cited text, then the client
    /// call, in order, live and from the block log. The log records the
    /// hosted call and result as hosted tool blocks carrying the provider's
    /// own JSON, and the kernel runs neither.
    ///
    /// Falsified by a hosted block missing or moved in either request, a
    /// live request that differs from the rehydrated one, citations lost on
    /// the way through the log, or a hosted call dispatched as a tool.
    #[tokio::test]
    async fn a_hosted_search_reply_keeps_its_order_live_and_hydrated() {
        use crate::llm::{ANTHROPIC_DIALECT, ContentBlock, MessageContent, ProviderRaw, Role as LlmRole, StreamEvent as E};
        let raw = |block: serde_json::Value| ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block };
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("hosted-order").await);
                let citations = raw(serde_json::json!([{ "type": "web_search_result_location", "url": "https://rust-lang.org" }]));
                let reply = vec![
                    E::TextStart, E::TextDelta("Searching.".into()), E::TextEnd,
                    E::HostedCall {
                        id: "srvtoolu_1".into(),
                        name: "web_search".into(),
                        input: serde_json::json!({ "query": "rust" }),
                        raw: raw(serde_json::json!({ "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "rust" } })),
                    },
                    E::HostedResult {
                        call_id: "srvtoolu_1".into(),
                        name: "web_search".into(),
                        content: "Rust <https://rust-lang.org>".into(),
                        is_error: false,
                        raw: raw(serde_json::json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [] })),
                    },
                    E::TextStart, E::TextDelta("Rust is a language.".into()), E::TextCitations(citations.clone()), E::TextEnd,
                    E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
                    E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
                ];
                let finish = vec![
                    E::TextStart, E::TextDelta("finished".into()), E::TextEnd,
                    E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
                ];
                let (mock, sent) = MockClient::new("unused")
                    .with_scripted_stream(vec![reply, finish])
                    .recording_sent_messages();
                let (documents, ctx, _player) =
                    drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;

                let sent = sent.lock();
                assert_eq!(sent.len(), 2, "one inference after the client call");
                let request = &sent[1];
                let assistant = request.iter().find(|m| m.role == LlmRole::Assistant).expect("the reply is replayed");
                let MessageContent::Blocks(blocks) = &assistant.content else { panic!("{assistant:?}") };
                let shape: Vec<String> = blocks.iter().map(|b| match b {
                    ContentBlock::Text { text } => format!("text:{text}"),
                    ContentBlock::HostedCall { id, .. } => format!("hosted_call:{id}"),
                    ContentBlock::HostedResult { call_id, content, .. } => format!("hosted_result:{call_id}:{content}"),
                    ContentBlock::CitedText { text, citations: c } => format!("cited:{text}:{}", *c == citations),
                    ContentBlock::ToolUse { id, .. } => format!("call:{id}"),
                    other => format!("{other:?}"),
                }).collect();
                assert_eq!(shape, [
                    "text:Searching.",
                    "hosted_call:srvtoolu_1",
                    "hosted_result:srvtoolu_1:Rust <https://rust-lang.org>",
                    "cited:Rust is a language.:true",
                    "call:call_1",
                ]);

                let log = documents.block_snapshots(ctx).unwrap();
                let hosted: Vec<_> = log.iter().filter(|b| b.tool_kind == Some(TypesToolKind::Hosted)).collect();
                assert_eq!(hosted.iter().map(|b| b.kind).collect::<Vec<_>>(), [BlockKind::ToolCall, BlockKind::ToolResult]);
                assert!(hosted.iter().all(|b| b.provider_payload.is_some()), "{hosted:?}");
                assert_eq!(hosted[1].status, Status::Done);

                let rehydrated = crate::llm::hydrate_from_blocks(&log);
                let live = serde_json::to_value(request).unwrap();
                let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
                assert_eq!(live, replayed, "live and rehydrated differ");
            })
            .await;
    }

    /// A reply the provider paused inside its own tool loop continues: the
    /// next request ends with the paused reply and adds no message after
    /// it, and the result that arrives in the next reply joins the call
    /// the paused one made.
    ///
    /// Falsified by a turn that ends at the pause, a message after the
    /// paused reply, or a result refused for a call an earlier reply made.
    #[tokio::test]
    async fn a_paused_reply_continues_without_a_new_message() {
        use crate::llm::{ANTHROPIC_DIALECT, ContentBlock, MessageContent, ProviderRaw, Role as LlmRole, StreamEvent as E};
        let raw = |block: serde_json::Value| ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block };
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("paused-reply").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                let paused = vec![
                    E::HostedCall {
                        id: "srvtoolu_1".into(),
                        name: "web_search".into(),
                        input: serde_json::json!({ "query": "rust" }),
                        raw: raw(serde_json::json!({ "type": "server_tool_use", "id": "srvtoolu_1" })),
                    },
                    E::Done { stop_reason: Some("pause_turn".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
                ];
                let resumed = vec![
                    E::HostedResult {
                        call_id: "srvtoolu_1".into(),
                        name: "web_search".into(),
                        content: "Rust <https://rust-lang.org>".into(),
                        is_error: false,
                        raw: raw(serde_json::json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1" })),
                    },
                    E::TextStart, E::TextDelta("Found it.".into()), E::TextEnd,
                    E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
                ];
                let (mock, sent) = MockClient::new("unused")
                    .with_scripted_stream(vec![paused, resumed])
                    .recording_sent_messages();
                let (documents, ctx, _player) =
                    drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;
                match completed.try_recv().expect("the turn completes").payload {
                    TurnFlow::Completed { reason, .. } => assert_eq!(reason, TurnStopReason::EndTurn),
                    other => panic!("expected Completed, got {other:?}"),
                }

                let sent = sent.lock();
                assert_eq!(sent.len(), 2, "the paused reply continues once");
                let last = sent[1].last().expect("a request");
                assert_eq!(last.role, LlmRole::Assistant, "the paused reply ends the request");
                assert!(matches!(&last.content, MessageContent::Blocks(b) if matches!(&b[..], [ContentBlock::HostedCall { .. }])), "{last:?}");

                let log = documents.block_snapshots(ctx).unwrap();
                let result = log.iter().find(|b| b.kind == BlockKind::ToolResult && b.tool_kind == Some(TypesToolKind::Hosted))
                    .expect("the result is recorded");
                let call = log.iter().find(|b| b.kind == BlockKind::ToolCall && b.tool_kind == Some(TypesToolKind::Hosted))
                    .expect("the call is recorded");
                assert_eq!(result.tool_call_id, Some(call.id), "the result joins the paused call");
            })
            .await;
    }

    /// Text that keeps streaming after its citations arrived (a provider
    /// that grounds mid-block) joins the cited text, in the block log and in
    /// the reply the next request carries.
    ///
    /// Falsified by a panic, a lost delta, or the citations dropped.
    #[tokio::test]
    async fn text_after_its_citations_joins_the_cited_text() {
        use crate::llm::{ContentBlock, GEMINI_DIALECT, MessageContent, ProviderRaw, Role as LlmRole, StreamEvent as E};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("late-text").await);
                let citations = ProviderRaw { dialect: GEMINI_DIALECT.into(), block: serde_json::json!({ "webSearchQueries": ["q"] }) };
                let reply = vec![
                    E::TextStart, E::TextDelta("Rust ".into()), E::TextCitations(citations.clone()), E::TextDelta("1.100.".into()), E::TextEnd,
                    E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
                    E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
                ];
                let answer = vec![
                    E::TextStart, E::TextDelta("Done.".into()), E::TextEnd,
                    E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
                ];
                let (mock, sent) = MockClient::new("unused").with_scripted_stream(vec![reply, answer]).recording_sent_messages();
                let (documents, ctx, _player) =
                    drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;
                let sent = sent.lock();
                let reply = sent[1].iter().find(|m| m.role == LlmRole::Assistant).expect("the reply");
                let MessageContent::Blocks(blocks) = &reply.content else { panic!("{reply:?}") };
                assert!(matches!(&blocks[0], ContentBlock::CitedText { text, citations: c } if text == "Rust 1.100." && *c == citations), "{blocks:?}");
                let log = documents.block_snapshots(ctx).unwrap();
                assert!(log.iter().any(|b| b.content == "Rust 1.100." && b.provider_payload.is_some()), "{log:?}");
            })
            .await;
    }

    /// A resumed reply is the paused one continued: when the continuation
    /// calls a client tool, the next request carries one reply holding the
    /// call, the result, and the tool use, exactly as hydration reads the
    /// log, and the prefix check sees an extension.
    ///
    /// Falsified by the paused reply and its continuation sent as two
    /// messages, or by live and rehydrated messages differing.
    #[tokio::test]
    async fn a_resumed_reply_is_one_message_live_and_hydrated() {
        use crate::llm::{ANTHROPIC_DIALECT, ProviderRaw, Role as LlmRole, StreamEvent as E};
        let raw = |block: serde_json::Value| ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block };
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("resumed-reply").await);
                let paused = vec![
                    E::HostedCall { id: "srvtoolu_1".into(), name: "web_search".into(), input: serde_json::json!({ "query": "rust" }),
                        raw: raw(serde_json::json!({ "type": "server_tool_use", "id": "srvtoolu_1" })) },
                    E::Done { stop_reason: Some("pause_turn".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
                ];
                let resumed = vec![
                    E::HostedResult { call_id: "srvtoolu_1".into(), name: "web_search".into(), content: "Rust <https://rust-lang.org>".into(),
                        is_error: false, raw: raw(serde_json::json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1" })) },
                    E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
                    E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
                ];
                let answer = vec![
                    E::TextStart, E::TextDelta("Done.".into()), E::TextEnd,
                    E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(30), output_tokens: Some(5), extra: None },
                ];
                let (mock, sent) = MockClient::new("unused")
                    .with_scripted_stream(vec![paused, resumed, answer])
                    .recording_sent_messages();
                let (documents, ctx, _player) =
                    drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;

                let sent = sent.lock();
                assert_eq!(sent.len(), 3, "{sent:#?}");
                let request = &sent[2];
                let replies: Vec<_> = request.iter().filter(|m| m.role == LlmRole::Assistant).collect();
                assert_eq!(replies.len(), 1, "one reply: {request:#?}");

                let log = documents.block_snapshots(ctx).unwrap();
                let rehydrated = crate::llm::hydrate_from_blocks(&log);
                let live = serde_json::to_value(request).unwrap();
                let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
                assert_eq!(live, replayed, "live and rehydrated differ");

                let first = crate::llm::prefix::SentPrefix::of(None, &[], &sent[1]);
                let next = crate::llm::prefix::SentPrefix::of(None, &[], request);
                assert_eq!(first.divergence(&next, request), None, "a resumed reply extends the paused request");
            })
            .await;
    }

    /// A hydration failure on an ANNOUNCED turn must still publish exactly one
    /// terminal event (`Failed`). The early `return` on `Err(())` otherwise leaves
    /// the OODA Act handoff with NO signal — silently dropping the turn off the
    /// design's "exactly one terminal event per announced turn" contract (§7),
    /// while the two stream-error paths and the clean tail all announce. An
    /// un-announced (interactive) turn stays silent even when hydration fails.
    async fn drive_failed_hydration(origin: TurnOrigin, kernel: Arc<Kernel>) -> ContextId {
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
        let documents: SharedBlockStore =
            Arc::new(BlockStore::with_flows(PrincipalId::new(), bus));
        // NO create_document for `ctx` → `block_snapshots` errors DocumentNotFound →
        // hydration fails before the stream begins. The anchor is fabricated; the
        // missing document is what we are exercising.
        let ctx = ContextId::new();
        let player = PrincipalId::new();
        let after = kaijutsu_types::BlockId::new(ctx, player, 0);

        let provider = Arc::new(Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n")));
        let kernel_db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let conversation_cache = Arc::new(ConversationCache::new(8));
        let interrupt = ContextInterruptState::new();
        let tool_ctx = crate::ExecContext::new(
            player,
            ctx,
            std::path::PathBuf::from("/"),
            SessionId::new(),
            kernel.id(),
        );

        let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
        process_llm_stream(
            provider,
            documents,
            ctx,
            "mock-model".to_string(),
            kernel.clone(),
            kernel_db,
            vec![],
            after,
            "system".to_string(),
            Some(1024),
            None,
            StreamTimeouts::from_policy(kernel.timeouts()),
            SlotTunables::default(),
            conversation_cache,
            player,
            None,
            tool_ctx,
            interrupt,
            turn_lease,
            origin,
            None,
        )
        .await;
        ctx
    }

    #[tokio::test]
    async fn failed_hydration_publishes_failed_when_announced() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("hydrate-fail").await);
                let mut failed = kernel.turn_flows().subscribe("turn.failed");
                let mut completed = kernel.turn_flows().subscribe("turn.completed");

                let ctx = drive_failed_hydration(TurnOrigin::Autonomous, kernel.clone()).await;

                let msg = failed
                    .try_recv()
                    .expect("an announced turn whose hydration fails must publish Failed");
                match msg.payload {
                    TurnFlow::Failed { context_id, .. } => assert_eq!(context_id, ctx),
                    other => panic!("expected Failed, got {other:?}"),
                }
                assert!(failed.try_recv().is_none(), "exactly one terminal event");
                assert!(
                    completed.try_recv().is_none(),
                    "a failed turn never publishes Completed"
                );
            })
            .await;
    }

    /// Failed hydration on an interactive turn still publishes `Failed`.
    #[tokio::test]
    async fn failed_hydration_announces_when_interactive() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("hydrate-fail").await);
                let mut failed = kernel.turn_flows().subscribe("turn.failed");

                let ctx = drive_failed_hydration(TurnOrigin::Interactive, kernel.clone()).await;

                let msg = failed
                    .try_recv()
                    .expect("a broken interactive turn must tell its client");
                match msg.payload {
                    TurnFlow::Failed {
                        context_id, origin, ..
                    } => {
                        assert_eq!(context_id, ctx);
                        assert_eq!(origin, TurnOrigin::Interactive);
                    }
                    other => panic!("expected Failed, got {other:?}"),
                }
                assert!(failed.try_recv().is_none(), "exactly one terminal event");
            })
            .await;
    }
}

/// Broker timeouts and interrupts use a paused clock for long-running calls.
#[cfg(test)]
mod tool_dispatch_timeout_tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    use crate::mcp::{
        CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification,
    };
    use kaijutsu_types::SessionId;

    use super::*;

    // ─────────────────────────────────────────────────────────────────
    // map_tool_dispatch_result — pure mapping, no I/O

    /// A failing tool that wrote a structured body must hand the model that
    /// body verbatim. Prefixing "Error: " onto the shell envelope made it
    /// unparseable and reported the failure twice — once in the prefix, once
    /// in the envelope's own `status`/`exit_code`.
    #[test]
    fn a_failing_tool_body_reaches_the_model_verbatim() {
        let envelope = kaijutsu_types::shell_envelope::ShellEnvelope {
            exit_code: Some(1),
            stderr: "boom".into(),
            ..kaijutsu_types::shell_envelope::ShellEnvelope::new(
                kaijutsu_types::shell_envelope::ShellStatus::Error,
            )
        };
        let body = envelope.to_value().to_string();
        let failed = crate::ExecResult {
            stdout: body.clone(),
            stderr: String::new(),
            exit_code: 1,
            success: false,
            output: None,
        };

        let out = map_tool_dispatch_result("shell", Ok(failed));
        assert!(out.is_error, "a nonzero exit is still an error");
        assert_eq!(out.content, body, "the body must not be editorialized");
        let parsed: serde_json::Value =
            serde_json::from_str(&out.content).expect("the model must receive parseable JSON");
        assert_eq!(parsed["exit_code"], 1);
        assert_eq!(parsed["status"], "error");
    }

    /// The ANSI regression this split closed: escape codes must not survive
    /// into either reader. Projecting the ENVELOPE finds nothing — its JSON
    /// spells an escape as the six characters `\u001b`, not a raw 0x1b — so
    /// the projection has to run on the command's real output, which is what
    /// step 4a extracts. Composed here exactly as the agentic loop composes
    /// it.
    #[test]
    fn ansi_escapes_survive_into_neither_the_block_nor_the_model() {
        let mut env = kaijutsu_types::shell_envelope::ShellEnvelope::new(
            kaijutsu_types::shell_envelope::ShellStatus::Done,
        );
        env.stdout = "\u{1b}[32mgreen\u{1b}[0m text".into();
        env.exit_code = Some(0);
        let tool_body = env.to_value().to_string();

        // Projecting the envelope directly is the no-op that made this a bug.
        assert!(
            crate::ansi_ingest::project(tool_body.as_bytes()).is_none(),
            "the envelope's JSON has no raw ESC to find — this is why 4a exists"
        );

        // Step 4a → 4b, as the loop does it.
        let recovered = ShellEnvelope::from_tool_result(&tool_body).expect("a shell envelope");
        let block_source = recovered.readable_output();
        let ansi = crate::ansi_ingest::project(block_source.as_bytes());
        let block_content = match ansi {
            Some(ref p) => p.text.clone(),
            None => block_source,
        };
        let model_content = recovered.with_clean_output(&block_content).to_value().to_string();

        assert_eq!(block_content, "green text", "the block holds clean output");
        assert!(
            !block_content.contains('\u{1b}'),
            "no raw escapes in the durable block"
        );
        assert!(
            !model_content.contains("\\u001b") && !model_content.contains('\u{1b}'),
            "no escapes, raw or spelled, reach the model: {model_content}"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&model_content).expect("the model still gets an envelope");
        assert_eq!(parsed["stdout"], "green text");
        assert_eq!(parsed["exit_code"], 0);
    }

    /// A tool that is NOT the shell keeps one text for both readers — the
    /// split must not change anything for the rest of the tool surface.
    #[test]
    fn a_non_shell_tool_body_reaches_the_block_verbatim() {
        let body = "some ordinary tool output";
        assert!(
            ShellEnvelope::from_tool_result(body).is_none(),
            "ordinary output is not an envelope, so block and model stay one text"
        );
    }

    /// The "Error: " prefix still exists for a tool that failed with nothing
    /// but stderr to show — removing it there would leave a bare message with
    /// no indication it was a failure.
    #[test]
    fn a_failing_tool_with_only_stderr_still_gets_the_prefix() {
        let out = map_tool_dispatch_result(
            "something",
            Ok(crate::ExecResult::failure(1, "it broke")),
        );
        assert!(out.is_error);
        assert_eq!(out.content, "Error: it broke");
    }

    // ─────────────────────────────────────────────────────────────────

    #[test]
    fn map_success_passes_stdout_through() {
        let ToolDispatch { content, is_error, payload, .. } =
            map_tool_dispatch_result("echo", Ok(crate::ExecResult::success("hi")));
        assert_eq!(content, "hi");
        assert!(!is_error);
        assert!(payload.is_none());
    }

    #[test]
    fn map_tool_failure_sets_generic_error_no_code() {
        let ToolDispatch { content, is_error, payload, .. } = map_tool_dispatch_result(
            "grep",
            Ok(crate::ExecResult::failure(1, "no matches")),
        );
        assert!(is_error);
        assert_eq!(content, "Error: no matches");
        let payload = payload.expect("failure carries a payload");
        assert!(payload.code.is_none(), "non-timeout tool failure has no `code`");
    }

    #[test]
    fn map_generic_mcp_error_sets_no_code() {
        let err = McpError::ToolNotFound {
            instance: InstanceId::new("x"),
            tool: "y".to_string(),
        };
        let ToolDispatch { content, is_error, payload, .. } = map_tool_dispatch_result("y", Err(err));
        assert!(is_error);
        assert!(content.starts_with("Execution error:"));
        let payload = payload.expect("execution error carries a payload");
        assert!(
            payload.code.is_none(),
            "a non-timeout McpError must not be mistaken for tool.timeout"
        );
    }

    #[test]
    fn map_policy_timeout_sets_tool_timeout_code_with_real_timeout_ms() {
        // The core of the Problem 1 fix: a broker policy timeout must map
        // to the SAME `code: "tool.timeout"` shape the old hardcoded-120s
        // outer wrapper produced, but using the REAL timeout_ms from the
        // broker's error, not a hardcoded number.
        let err = McpError::Policy(PolicyError::Timeout {
            instance: InstanceId::new("builtin.shell"),
            timeout_ms: 4242,
        });
        let ToolDispatch { content, is_error, payload, .. } = map_tool_dispatch_result("shell", Err(err));
        assert!(is_error);
        assert!(
            content.contains("shell") && content.contains("timed out"),
            "got: {content:?}"
        );
        assert!(
            content.contains("4.2"),
            "message should reflect the real 4242ms timeout, not a hardcoded 120s: {content:?}"
        );
        let payload = payload.expect("timeout carries a payload");
        assert_eq!(
            payload.code.as_deref(),
            Some("tool.timeout"),
            "must keep the same code so existing consumers matching on it keep working"
        );
        assert!(
            payload
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("4.2")),
            "detail should carry the real timeout_ms-derived duration: {payload:?}"
        );
    }

    /// A gate refusal reaching the model's own tool path is a verdict, and
    /// the three kinds settle their blocks differently. Before this, every
    /// refusal fell into the generic arm: content prefixed "Execution
    /// error", no code, and `Status::Error` derived from `is_error` — so a
    /// pending ask read as a failed tool call to the model, to the context
    /// list, and to ACP.
    ///
    /// Falsified by deriving `status` from `is_error` again, or by letting
    /// a refusal fall through to the generic arm.
    #[test]
    fn a_pending_gate_stays_loud_but_does_not_settle_as_a_failure() {
        let err = McpError::refused_gate(
            kaijutsu_types::RefusalKind::Pending,
            "shell_write",
            Some(kaijutsu_types::AskRef {
                request_id: "01a05d19-0000-7000-8000-000000000000".to_string(),
                status: kaijutsu_types::AskStatus::Pending,
            }),
            "nothing was run",
        );
        let out = map_tool_dispatch_result("shell_write", Err(err));

        assert!(out.is_error, "a refusal is never a quiet success");
        assert_eq!(
            out.status,
            Status::Waiting,
            "an unanswered question is not a refusal; the blocks must not say it was",
        );
        assert!(
            !out.content.contains("Execution error"),
            "a verdict is not a crash: {}",
            out.content
        );
        assert!(
            out.content.contains("01a05d19-0000-7000-8000-000000000000"),
            "the model must be handed the ask id: {}",
            out.content
        );
    }

    /// A pending ask is not an error: the `ToolResult` block already carries
    /// the refusal's text via `content`, and nothing outside this file reads
    /// a `gate.pending` error child. The fill touches only the linked pair,
    /// never a sibling error child, so one authored here would stay in the
    /// log saying nothing ran after the pair carries the real output.
    ///
    /// `is_error` still reports true (a refusal is loud, always); only the
    /// block-store payload is withheld. Falsified by authoring a payload
    /// for a `Waiting` dispatch again.
    #[test]
    fn a_pending_gate_carries_no_error_payload_to_author() {
        let err = McpError::refused_gate(
            kaijutsu_types::RefusalKind::Pending,
            "shell_write",
            Some(kaijutsu_types::AskRef {
                request_id: "01a05d19-0000-7000-8000-000000000000".to_string(),
                status: kaijutsu_types::AskStatus::Pending,
            }),
            "nothing was run",
        );
        let out = map_tool_dispatch_result("shell_write", Err(err));

        assert_eq!(out.status, Status::Waiting);
        assert!(out.is_error, "a refusal is still loud on the D-28 channel");
        assert!(
            out.payload.is_none(),
            "a Waiting dispatch must not carry an error payload to author; got: {:?}",
            out.payload
        );
    }

    /// The neighbouring kinds settle `Error` — nothing is coming back for a
    /// denial or a broken control, and a block left `Waiting` would name a
    /// question no one is composing.
    #[test]
    fn a_denial_and_a_broken_gate_settle_as_errors() {
        for (kind, code) in [
            (kaijutsu_types::RefusalKind::Denied, "gate.denied"),
            (kaijutsu_types::RefusalKind::GateUnavailable, "gate.unavailable"),
        ] {
            let err = McpError::refused_gate(kind, "shell_write", None, "no");
            let out = map_tool_dispatch_result("shell_write", Err(err));
            assert!(out.is_error);
            assert_eq!(out.status, Status::Error, "{kind} has no answer coming");
            assert_eq!(out.payload.expect("payload").code.as_deref(), Some(code));
        }
    }

    #[test]
    fn map_other_policy_errors_are_not_mistaken_for_timeout() {
        // Only PolicyError::Timeout gets the tool.timeout code — a
        // concurrency-cap or result-too-large policy error must still fall
        // through to the generic path (no `code`), same as before.
        let err = McpError::Policy(PolicyError::ConcurrencyCap {
            instance: InstanceId::new("builtin.shell"),
            max: 4,
        });
        let ToolDispatch { is_error, payload, .. } = map_tool_dispatch_result("shell", Err(err));
        assert!(is_error);
        let payload = payload.expect("payload present");
        assert!(payload.code.is_none());
    }

    // ─────────────────────────────────────────────────────────────────
    // dispatch_and_map_tool_result — real kernel + broker, paused clock
    // ─────────────────────────────────────────────────────────────────

    /// A single-tool `McpServerLike` that sleeps for a fixed duration then
    /// returns success — stands in for a slow shell command / cargo build.
    struct SleepyServer {
        id: InstanceId,
        sleep_for: Duration,
        notif_tx: broadcast::Sender<ServerNotification>,
    }

    impl SleepyServer {
        fn new(id: &str, sleep_for: Duration) -> Self {
            let (notif_tx, _) = broadcast::channel(4);
            Self {
                id: InstanceId::new(id),
                sleep_for,
                notif_tx,
            }
        }
    }

    #[async_trait]
    impl McpServerLike for SleepyServer {
        fn instance_id(&self) -> &InstanceId {
            &self.id
        }

        async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool {
                instance: self.id.clone(),
                name: "sleep".to_string(),
                description: None,
                input_schema: serde_json::json!({ "type": "object" }),
            }])
        }

        async fn call_tool(
            &self,
            _params: KernelCallParams,
            _ctx: &CallContext,
            _cancel: CancellationToken,
        ) -> McpResult<KernelToolResult> {
            tokio::time::sleep(self.sleep_for).await;
            Ok(KernelToolResult::text("done"))
        }

        fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
            self.notif_tx.subscribe()
        }
    }

    /// Build an ephemeral kernel with `napper`/`sleep` registered under the
    /// given `call_timeout`, bound into a fresh context. Returns
    /// `(kernel, ExecContext)` ready for `dispatch_and_map_tool_result`.
    async fn kernel_with_sleepy_tool(
        name: &str,
        sleep_for: Duration,
        call_timeout: Duration,
    ) -> (Arc<Kernel>, crate::ExecContext) {
        let kernel = Arc::new(Kernel::new_ephemeral(name).await);
        let ctx = ContextId::new();
        let server = Arc::new(SleepyServer::new("napper", sleep_for));
        kernel
            .broker()
            .register(
                server,
                InstancePolicy {
                    call_timeout,
                    max_result_bytes: 1024,
                    max_concurrency: 4,
                },
            )
            .await
            .unwrap();
        kernel
            .broker()
            .set_binding(
                ctx,
                ContextToolBinding::with_instances(vec![InstanceId::new("napper")]),
            )
            .await.unwrap();
        let tool_ctx = crate::ExecContext::new(
            PrincipalId::new(),
            ctx,
            PathBuf::from("/"),
            SessionId::new(),
            kernel.id(),
        );
        (kernel, tool_ctx)
    }

    #[tokio::test(start_paused = true)]
    async fn low_policy_timeout_produces_tool_timeout_result() {
        let (kernel, tool_ctx) =
            kernel_with_sleepy_tool("timeout-low", Duration::from_secs(5), Duration::from_millis(50))
                .await;

        let ToolDispatch { content, is_error, payload, .. } = dispatch_and_map_tool_result(
            &kernel,
            "sleep",
            "{}",
            &tool_ctx,
            CancellationToken::new(),
        )
        .await;

        assert!(is_error, "a call exceeding the low policy timeout must error");
        let payload = payload.expect("timeout carries a payload");
        assert_eq!(payload.code.as_deref(), Some("tool.timeout"));
        assert!(content.contains("timed out"), "got: {content:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn regression_call_exceeding_old_hardcoded_120s_succeeds_when_policy_allows_more() {
        // The regression guard for the removed `TOOL_TIMEOUT_SECS = 120`
        // const: with the per-instance policy timeout set ABOVE 120s, a
        // call that runs LONGER than 120s (but under the policy timeout)
        // must still succeed. Paused clock ⇒ this is instant, not a
        // 125-second test.
        let (kernel, tool_ctx) = kernel_with_sleepy_tool(
            "timeout-regress",
            Duration::from_secs(125),
            Duration::from_secs(130),
        )
        .await;

        let ToolDispatch { content, is_error, payload, .. } = dispatch_and_map_tool_result(
            &kernel,
            "sleep",
            "{}",
            &tool_ctx,
            CancellationToken::new(),
        )
        .await;

        assert!(
            !is_error,
            "a call under the configured 130s policy timeout must succeed even though it \
             exceeds the OLD hardcoded 120s wrapper — got error: {content:?} / {payload:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn update_policy_raising_timeout_above_120s_lets_the_call_through() {
        // Mirrors the real `kj policy set` path (`Broker::update_policy`,
        // the same mutation `kj policy set` performs): a timeout that
        // starts low is raised live, past the old hardcoded 120s ceiling,
        // and the very next call honors the new value.
        let (kernel, tool_ctx) = kernel_with_sleepy_tool(
            "timeout-update",
            Duration::from_secs(125),
            Duration::from_millis(50), // would fail outright if left as-is
        )
        .await;

        kernel
            .broker()
            .update_policy(&InstanceId::new("napper"), Some(Duration::from_secs(130)), None)
            .await
            .unwrap();

        let ToolDispatch { content, is_error, .. } = dispatch_and_map_tool_result(
            &kernel,
            "sleep",
            "{}",
            &tool_ctx,
            CancellationToken::new(),
        )
        .await;

        assert!(
            !is_error,
            "`kj policy set` raising call_timeout above 120s must actually take effect once \
             the redundant loop-level timeout is gone — got: {content:?}"
        );
    }
}

/// Pending refusals retain the ask identity needed for result settlement.
#[cfg(test)]
mod ask_link_tests {
    use super::*;

    fn pending_refusal(ask: &str) -> McpError {
        McpError::refused_gate(
            kaijutsu_types::RefusalKind::Pending,
            "shell_write",
            Some(kaijutsu_types::AskRef {
                request_id: ask.to_string(),
                status: kaijutsu_types::AskStatus::Pending,
            }),
            "nothing was run",
        )
    }

    /// The settle sites have nothing to hand the ledger if the mapping drops
    /// the ask id — the link would silently never write.
    #[test]
    fn a_pending_refusal_carries_its_ask_id_out_of_the_mapping() {
        let out = map_tool_dispatch_result("shell_write", Err(pending_refusal("01a05d19-ask")));
        assert_eq!(out.status, Status::Waiting, "a pending ask is not a failure");
        assert_eq!(
            out.ask_id.as_deref(),
            Some("01a05d19-ask"),
            "the ask id must reach the settle site that links the pair"
        );
    }

    /// A denial settles its blocks `Error`: there is nothing left holding the
    /// ask, so there is nothing to link.
    #[test]
    fn a_denial_carries_no_ask_to_link() {
        let denied = McpError::refused_gate(
            kaijutsu_types::RefusalKind::Denied,
            "shell_write",
            None,
            "not this time",
        );
        let out = map_tool_dispatch_result("shell_write", Err(denied));
        assert_eq!(out.status, Status::Error);
        assert_eq!(out.ask_id, None);
    }


}

#[cfg(test)]
mod usage_tests {
    //! Token-usage gauge coverage (`ContextUsageRow`).
    use super::*;
    use crate::block_store::DocumentKind;
    use crate::kernel_db::KernelDb;
    use crate::llm::{
        ClaudeUsageExtra, MockClient, OpenAiCompatUsageExtra, Provider, UsageExtra,
    };
    use kaijutsu_types::SessionId;

    use crate::runtime::interrupt::ContextInterruptState;
    use crate::runtime::turn_state::ConversationCache;

    /// Build-and-drive helper: like `publish_tests::drive_one_turn` but takes
    /// an explicit `Provider` (so a test can script `StreamEvent`s via
    /// `MockClient::with_scripted_stream`) and hands back the `kernel_db`
    /// handle so a test can inspect the persisted `ContextUsageRow`.
    /// `pre_seed_blocks` inserts that many extra text blocks before the
    /// turn's own seed block — used by the large-history regression test.
    async fn drive_turn_with(
        provider: Provider,
        pre_seed_blocks: usize,
        kernel: Arc<Kernel>,
    ) -> (
        SharedBlockStore,
        ContextId,
        PrincipalId,
        Arc<parking_lot::Mutex<KernelDb>>,
    ) {
        drive_turn_with_breakpoints(provider, pre_seed_blocks, kernel, &[]).await
    }

    /// Like `drive_turn_with`, but seeds `breakpoints` as this context's
    /// `cache_breakpoints` before driving the turn — the TTL-selection tests
    /// need a real breakpoint row for `process_llm_stream` to read via
    /// `list_cache_breakpoints`, same as the rc-populated production path.
    async fn drive_turn_with_breakpoints(
        provider: Provider,
        pre_seed_blocks: usize,
        kernel: Arc<Kernel>,
        breakpoints: &[CacheTarget],
    ) -> (
        SharedBlockStore,
        ContextId,
        PrincipalId,
        Arc<parking_lot::Mutex<KernelDb>>,
    ) {
        drive_turn_seeded(provider, pre_seed_blocks, kernel, |db, ctx| {
            for bp in breakpoints {
                db.add_cache_breakpoint(ctx, bp).unwrap();
            }
        })
        .await
    }

    /// Like `drive_turn_with`, but runs `seed` on the kernel database after the
    /// context row exists and before the turn starts.
    pub(super) async fn drive_turn_seeded(
        provider: Provider,
        pre_seed_blocks: usize,
        kernel: Arc<Kernel>,
        seed: impl FnOnce(&mut KernelDb, ContextId),
    ) -> (
        SharedBlockStore,
        ContextId,
        PrincipalId,
        Arc<parking_lot::Mutex<KernelDb>>,
    ) {
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let player = PrincipalId::new();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();

        let mut last: Option<kaijutsu_types::BlockId> = None;
        for i in 0..pre_seed_blocks {
            let id = documents
                .insert_block_as(
                    ctx,
                    None,
                    last.as_ref(),
                    Role::User,
                    BlockKind::Text,
                    format!("history block {i}"),
                    Status::Done,
                    ContentType::Plain,
                    Some(player),
                )
                .unwrap();
            last = Some(id);
        }

        // The user/seed block the turn anchors after.
        let after = documents
            .insert_block_as(
                ctx,
                None,
                last.as_ref(),
                Role::User,
                BlockKind::Text,
                "write a phrase",
                Status::Done,
                ContentType::Plain,
                Some(player),
            )
            .unwrap();

        let provider = Arc::new(provider);
        let kernel_db = kernel.kernel_db().clone();
        // The journal created the document; usage also needs its context row.
        {
            let mut db = kernel_db.lock();
            db.insert_context(&crate::ContextRow {
                context_id: ctx,
                label: None,
                system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: player,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: None,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
            })
            .unwrap();
            seed(&mut db, ctx);
        }
        let conversation_cache = Arc::new(ConversationCache::new(8));
        let interrupt = ContextInterruptState::new();
        let tool_ctx = crate::ExecContext::new(
            player,
            ctx,
            std::path::PathBuf::from("/"),
            SessionId::new(),
            kernel.id(),
        )
        .with_actor(actor, Some(reviewer));

        let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
        // `Some` provenance means a started turn has a row to add counts to.
        kernel_db.lock().begin_turn(&crate::TurnStart {
            turn_id: turn_lease.id(), context_id: ctx, performer: actor,
            role: "default".into(), provider: "mock".into(), model: "mock-model".into(),
            started_at: kaijutsu_types::now_millis() as i64,
        }).unwrap();
        process_llm_stream(
            provider,
            documents.clone(),
            ctx,
            "mock-model".to_string(),
            kernel.clone(),
            kernel_db.clone(),
            vec![],
            after,
            "system".to_string(),
            Some(1024),
            None,
            StreamTimeouts::from_policy(kernel.timeouts()),
            SlotTunables::default(),
            conversation_cache,
            player,
            Some(TurnProvenance {
                performer: crate::CharacterIdentity {
                    principal_id: actor,
                    name: "Coder".to_string(),
                },
                reviewer: crate::CharacterIdentity {
                    principal_id: reviewer,
                    name: "Lead".to_string(),
                },
                review_source: crate::approval_identity::ReviewSource::Senpai,
            }),
            tool_ctx,
            interrupt,
            turn_lease,
            TurnOrigin::Autonomous,
            None,
        )
        .await;

        (documents, ctx, player, kernel_db)
    }

    #[tokio::test]
    async fn single_call_usage_lands_on_context_with_claude_cache_normalized() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-single").await);
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                    vec![vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("ok".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(42),
                            output_tokens: Some(7),
                            extra: Some(UsageExtra::Claude(ClaudeUsageExtra {
                                cache_read_input_tokens: 10,
                                cache_creation_input_tokens: 5, cache_creation_1h_input_tokens: 0,
                                ..Default::default()
                            })),
                        },
                    ]],
                ));

                let (_documents, ctx, _player, kernel_db) =
                    drive_turn_with(provider, 0, kernel.clone()).await;

                let usage = kernel_db
                    .lock()
                    .get_context_usage(ctx)
                    .unwrap()
                    .expect("a completed call must record usage");
                assert_eq!(
                    usage.input_tokens, 57,
                    "Claude's input_tokens excludes cache tokens — total prompt size is \
                     42 + cache_read(10) + cache_creation(5) = 57"
                );
                assert_eq!(usage.output_tokens, 7);
                assert_eq!(usage.cache_read_tokens, 10);
                assert_eq!(usage.cache_write_tokens, 5);
                assert_eq!(usage.provider, "mock");
                assert_eq!(usage.model, "mock-model");
                assert_eq!(
                    usage.cache_ttl_secs, 0,
                    "no cache breakpoints configured for this context — 0, not a guess"
                );
            })
            .await;
    }

    /// A call that failed after the provider reported its counts still spent
    /// them: the turn's row sums them and the gauge keeps them.
    #[tokio::test]
    async fn a_failed_call_that_reported_usage_is_recorded() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-failed-call").await);
                let error = crate::llm::StreamError::new(
                    crate::llm::StreamErrorKind::Truncated("pause_turn".into()),
                    "the reply paused",
                )
                .with_usage(crate::llm::SpentUsage {
                    input_tokens: Some(42),
                    output_tokens: Some(7),
                    extra: Some(UsageExtra::Claude(ClaudeUsageExtra {
                        cache_read_input_tokens: 10,
                        cache_creation_input_tokens: 5, cache_creation_1h_input_tokens: 0,
                        ..Default::default()
                    })),
                });
                let provider = Provider::Mock(
                    MockClient::new("unused").with_scripted_stream(vec![vec![StreamEvent::Error(error)]]),
                );

                let (_documents, ctx, _player, kernel_db) =
                    drive_turn_with(provider, 0, kernel.clone()).await;

                let db = kernel_db.lock();
                let usage = db.get_context_usage(ctx).unwrap().expect("a failed call's spend is recorded");
                assert_eq!((usage.input_tokens, usage.output_tokens), (57, 7));
                let totals = db.context_turn_totals(ctx).unwrap();
                assert_eq!(
                    (totals.llm_calls, totals.input_tokens, totals.output_tokens, totals.cache_read_tokens, totals.cache_write_tokens),
                    (1, 42, 7, 10, 5)
                );
            })
            .await;
    }

    /// The TTL-selection path: a Claude-shaped `Done` with cache breakpoints
    /// of MIXED ttls configured on the context must record the LONGEST one,
    /// not the first, the last, or a sum.
    #[tokio::test]
    async fn claude_call_with_mixed_ttl_breakpoints_records_the_longest() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-ttl-mixed").await);
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                    vec![vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("ok".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(42),
                            output_tokens: Some(7),
                            extra: Some(UsageExtra::Claude(ClaudeUsageExtra {
                                cache_read_input_tokens: 10,
                                cache_creation_input_tokens: 5, cache_creation_1h_input_tokens: 0,
                                ..Default::default()
                            })),
                        },
                    ]],
                ));

                let (_documents, ctx, _player, kernel_db) = drive_turn_with_breakpoints(
                    provider,
                    0,
                    kernel.clone(),
                    &[
                        CacheTarget::Tools(crate::llm::CacheTtl::Ephemeral),
                        CacheTarget::System(crate::llm::CacheTtl::Extended),
                    ],
                )
                .await;

                let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
                assert_eq!(
                    usage.cache_ttl_secs, 3600,
                    "Extended (3600s) must win over Ephemeral (300s) when mixed"
                );
            })
            .await;
    }

    /// A provider path that never builds breakpoints (anything but Claude's
    /// `build()`) must record 0 even when the context has breakpoints
    /// configured — a breakpoint sitting unused in storage is not a TTL the
    /// request actually applied.
    #[tokio::test]
    async fn non_claude_call_with_breakpoints_configured_records_zero_ttl() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-ttl-non-claude").await);
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                    vec![vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("ok".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(100),
                            output_tokens: Some(20),
                            extra: Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
                                prompt_cache_hit_tokens: 80,
                                prompt_cache_miss_tokens: 20,
                                reasoning_tokens: 0,
                                prompt_cache_write_tokens: 0, ..Default::default()
                            })),
                        },
                    ]],
                ));

                let (_documents, ctx, _player, kernel_db) = drive_turn_with_breakpoints(
                    provider,
                    0,
                    kernel.clone(),
                    &[CacheTarget::Tools(crate::llm::CacheTtl::Extended)],
                )
                .await;

                let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
                assert_eq!(
                    usage.cache_ttl_secs, 0,
                    "DeepSeek/OpenAI-compat build() ignores cache_breakpoints — a \
                     configured breakpoint here is dead storage, not an applied TTL"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn openai_compat_prompt_tokens_already_include_cache_split() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-openai").await);
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                    vec![vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("ok".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(100),
                            output_tokens: Some(20),
                            extra: Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
                                prompt_cache_hit_tokens: 80,
                                prompt_cache_miss_tokens: 20,
                                reasoning_tokens: 3,
                                prompt_cache_write_tokens: 0, ..Default::default()
                            })),
                        },
                    ]],
                ));

                let (_documents, ctx, _player, kernel_db) =
                    drive_turn_with(provider, 0, kernel.clone()).await;

                let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
                assert_eq!(
                    usage.input_tokens, 100,
                    "prompt_tokens (100) already includes the hit(80)+miss(20) split — \
                     adding cache_read again would double-count to 180"
                );
                assert_eq!(usage.output_tokens, 20);
                assert_eq!(usage.cache_read_tokens, 80);
                assert_eq!(usage.reasoning_tokens, 3);
            })
            .await;
    }

    /// The critical accumulation-model test: a tool-call round-trip means TWO
    /// LLM calls inside one user turn. The persisted usage must reflect only
    /// the LAST call (150 in + 30 out), never the sum across iterations
    /// (250 + 50) — each call resends the whole growing conversation, so
    /// summing would multiply-count it.
    #[tokio::test]
    async fn multi_iteration_turn_keeps_only_final_call_usage() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-multi").await);
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                    vec![
                        // Iteration 1: a tool call, forcing a second round-trip.
                        // The tool doesn't need to exist — dispatch against an
                        // unbound test context gracefully errors (ToolNotFound),
                        // which still produces a ToolResult and continues the
                        // loop, exactly like a real failed tool call would.
                        vec![
                            StreamEvent::ToolUse {
                                id: "call_1".into(),
                                name: "nonexistent_tool".into(),
                                input: serde_json::json!({}),
                                signature: None,
                            },
                            StreamEvent::Done {
                                stop_reason: Some("tool_use".into()),
                                input_tokens: Some(100),
                                output_tokens: Some(20),
                                extra: None,
                            },
                        ],
                        // Iteration 2: final text, no more tool calls — the loop
                        // stops here.
                        vec![
                            StreamEvent::TextStart,
                            StreamEvent::TextDelta("done".into()),
                            StreamEvent::TextEnd,
                            StreamEvent::Done {
                                stop_reason: Some("end_turn".into()),
                                input_tokens: Some(150),
                                output_tokens: Some(30),
                                extra: None,
                            },
                        ],
                    ],
                ));

                let (_documents, ctx, _player, kernel_db) =
                    drive_turn_with(provider, 0, kernel.clone()).await;

                let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
                assert_eq!(
                    (usage.input_tokens, usage.output_tokens),
                    (150, 30),
                    "must equal the LAST iteration's usage only — summing (100+150, 20+30) \
                     would multiply-count the resent history"
                );
            })
            .await;
    }

    /// A `Done` carrying NO token counts must NOT overwrite the context's
    /// good snapshot with zeros.
    ///
    /// "The provider never told us" and "the provider said zero" are
    /// different facts, and the persist is an unconditional upsert over the
    /// context's single row — so conflating them DESTROYS real data. The
    /// OpenAI-compatible path only learns usage from a final chunk that never
    /// arrives when a stream is cancelled first (`llm/openai/stream.rs` yields
    /// `None` for both counts), so before the guard a hard interrupt would
    /// silently reset the dock gauge from a true "234k/1M" to "0" and leave
    /// it lying until the next completed call.
    ///
    /// Scripts exactly that: a good first round-trip, then a second whose
    /// `Done` reports nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn done_without_token_counts_does_not_clobber_a_good_snapshot() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-nocounts").await);
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                    vec![
                        // Round-trip 1: a real, complete measurement.
                        vec![
                            StreamEvent::ToolUse {
                                id: "call_1".into(),
                                name: "nonexistent_tool".into(),
                                input: serde_json::json!({}),
                                signature: None,
                            },
                            StreamEvent::Done {
                                stop_reason: Some("tool_use".into()),
                                input_tokens: Some(234_000),
                                output_tokens: Some(1_200),
                                extra: None,
                            },
                        ],
                        // Round-trip 2: ends with no usage reported at all —
                        // the cancelled-OpenAI-stream shape.
                        vec![
                            StreamEvent::TextStart,
                            StreamEvent::TextDelta("interrupted".into()),
                            StreamEvent::TextEnd,
                            StreamEvent::Done {
                                stop_reason: None,
                                input_tokens: None,
                                output_tokens: None,
                                extra: None,
                            },
                        ],
                    ],
                ));

                let (_documents, ctx, _player, kernel_db) =
                    drive_turn_with(provider, 0, kernel.clone()).await;

                let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
                assert_eq!(
                    (usage.input_tokens, usage.output_tokens),
                    (234_000, 1_200),
                    "a usage-less Done must leave the previous snapshot intact — writing \
                     unwrap_or(0) here makes the gauge read 0 after any interrupted turn"
                );
            })
            .await;
    }

    /// Regression: large histories are not auto-compacted or summarized into Drift blocks.
    #[tokio::test]
    async fn large_history_is_never_auto_compacted() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-no-compact").await);
                let provider = Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n"));

                let (documents, ctx, _player, _kernel_db) =
                    drive_turn_with(provider, 250, kernel.clone()).await;

                let blocks = documents.block_snapshots(ctx).unwrap();
                assert!(
                    !blocks.iter().any(|b| b.kind == BlockKind::Drift),
                    "no Drift summary should appear — nothing collapses old history anymore"
                );
                // 250 history blocks + 1 turn seed + 1 model reply.
                assert_eq!(blocks.len(), 252);
            })
            .await;
    }

    /// `llm.turn` records usage once at turn exit using the final call's snapshot.
    /// Uses a process-wide default subscriber so cached callsite `Interest` sees it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn turn_span_records_usage_once_with_the_final_call() {
        use std::sync::Mutex as StdMutex;
        use std::thread::ThreadId;
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
        use tracing_subscriber::registry::LookupSpan;

        #[derive(Default)]
        struct Seen {
            count: usize,
            last: Option<u64>,
            text: Option<String>,
        }
        #[derive(Default)]
        struct SpanSeen {
            thread: Option<ThreadId>,
            fields: HashMap<String, Seen>,
        }
        #[derive(Clone, Default)]
        struct RecordCounter(Arc<StdMutex<HashMap<u64, SpanSeen>>>);
        struct Count<'a>(&'a mut HashMap<String, Seen>);
        impl Visit for Count<'_> {
            fn record_u64(&mut self, field: &Field, value: u64) {
                let seen = self.0.entry(field.name().to_string()).or_default();
                seen.count += 1;
                seen.last = Some(value);
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                let seen = self.0.entry(field.name().to_string()).or_default();
                seen.count += 1;
                seen.text = Some(format!("{value:?}"));
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                let seen = self.0.entry(field.name().to_string()).or_default();
                seen.count += 1;
                seen.text = Some(value.to_string());
            }
        }
        impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for RecordCounter {
            fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
                if attrs.metadata().name() != "llm.turn" {
                    return;
                }
                let mut spans = self.0.lock().unwrap();
                let seen = spans.entry(id.into_u64()).or_default();
                seen.thread = Some(std::thread::current().id());
                attrs.record(&mut Count(&mut seen.fields));
            }
            fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
                let span = ctx.span(id).expect("a recorded span exists");
                if span.name() != "llm.turn" {
                    return;
                }
                let mut spans = self.0.lock().unwrap();
                values.record(&mut Count(&mut spans.entry(id.into_u64()).or_default().fields));
            }
        }

        let counter = RecordCounter::default();
        tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(counter.clone()),
        )
        .expect("this is the only global subscriber the kernel test binary installs");
        let here = std::thread::current().id();

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("usage-span-once").await);
                // A callsite whose registration straddled the install above
                // may still hold the interest it computed against no
                // subscriber; recompute now that they have all landed.
                tracing::callsite::rebuild_interest_cache();
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                    vec![
                        // A cut reports no usage; the span counts it apart.
                        vec![StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::CapacityCut, "cut"))],
                        vec![
                            StreamEvent::ToolUse {
                                id: "call_1".into(),
                                name: "nonexistent_tool".into(),
                                input: serde_json::json!({}),
                                signature: None,
                            },
                            StreamEvent::Done {
                                stop_reason: Some("tool_use".into()),
                                input_tokens: Some(100),
                                output_tokens: Some(20),
                                extra: None,
                            },
                        ],
                        vec![
                            StreamEvent::TextStart,
                            StreamEvent::TextDelta("done".into()),
                            StreamEvent::TextEnd,
                            StreamEvent::Done {
                                stop_reason: Some("end_turn".into()),
                                input_tokens: Some(150),
                                output_tokens: Some(30),
                                extra: None,
                            },
                        ],
                    ],
                ));
                drive_turn_with(provider, 0, kernel.clone()).await;
            })
            .await;

        let spans = counter.0.lock().unwrap();
        let mine: Vec<&SpanSeen> = spans.values().filter(|s| s.thread == Some(here)).collect();
        assert_eq!(
            mine.len(),
            1,
            "this thread drove one turn, so one llm.turn span was created here"
        );
        let seen = &mine[0].fields;
        for field in ["context.id", "principal.id", "actor.id", "reviewer.id", "review.source"] {
            assert!(
                seen.get(field).and_then(|value| value.text.as_ref()).is_some(),
                "{field} was not recorded on llm.turn",
            );
        }
        assert_ne!(seen["principal.id"].text, seen["actor.id"].text);
        assert_ne!(seen["actor.id"].text, seen["reviewer.id"].text);
        assert_eq!(seen["actor.name"].text.as_deref(), Some("Coder"));
        assert_eq!(seen["reviewer.name"].text.as_deref(), Some("Lead"));
        assert_eq!(seen["review.source"].text.as_deref(), Some("senpai"));
        for field in [
            "llm.usage.input_tokens",
            "llm.usage.output_tokens",
            "llm.usage.cache_read_tokens",
            "llm.usage.cache_write_tokens",
            "llm.usage.reasoning_tokens",
            "llm.response.stop_reason",
        ] {
            let s = seen
                .get(field)
                .unwrap_or_else(|| panic!("{field} was never recorded on llm.turn"));
            assert_eq!(
                s.count, 1,
                "{field} recorded {} times on one llm.turn span — the fmt layer appends \
                 every record, so a per-call record grows every log line",
                s.count
            );
        }
        assert_eq!(
            seen["llm.usage.input_tokens"].last,
            Some(150),
            "the span carries the final call's usage, not the first's"
        );
        assert_eq!(seen["llm.usage.output_tokens"].last, Some(30));
        assert_eq!(seen["llm.stream_cuts"].count, 1, "one cut, recorded once at turn exit");
        assert_eq!(seen["llm.stream_cuts"].last, Some(1));
    }
}

#[cfg(test)]
mod error_child_anchor_tests {
    //! Verifies document ordering when a failed tool call inserts an error child block.
    use super::*;
    use crate::block_store::DocumentKind;
    use crate::llm::{MockClient, Provider};
    use kaijutsu_types::SessionId;

    use crate::runtime::interrupt::ContextInterruptState;
    use crate::runtime::turn_state::ConversationCache;

    /// Drive one `process_llm_stream` turn against a scripted Mock provider,
    /// same shape as `publish_tests::drive_turn_with` and
    /// `usage_tests::drive_turn_with`.
    async fn drive_turn_with(provider: Provider, kernel: Arc<Kernel>) -> (SharedBlockStore, ContextId) {
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let player = PrincipalId::new();
        let after = documents
            .insert_block_as(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "run the tool",
                Status::Done,
                ContentType::Plain,
                Some(player),
            )
            .unwrap();

        let provider = Arc::new(provider);
        let kernel_db = kernel.kernel_db().clone();
        let conversation_cache = Arc::new(ConversationCache::new(8));
        let interrupt = ContextInterruptState::new();
        let tool_ctx = crate::ExecContext::new(
            player,
            ctx,
            std::path::PathBuf::from("/"),
            SessionId::new(),
            kernel.id(),
        );

        let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
        process_llm_stream(
            provider,
            documents.clone(),
            ctx,
            "mock-model".to_string(),
            kernel.clone(),
            kernel_db,
            vec![],
            after,
            "system".to_string(),
            Some(1024),
            None,
            StreamTimeouts::from_policy(kernel.timeouts()),
            SlotTunables::default(),
            conversation_cache,
            player,
            None,
            tool_ctx,
            interrupt,
            turn_lease,
            TurnOrigin::Autonomous,
            None,
        )
        .await;

        (documents, ctx)
    }

    /// A failed tool call (`nonexistent_tool` against an unbound context,
    /// same fixture `usage_tests::multi_iteration_turn_keeps_only_final_call_usage`
    /// uses) authors an Error child off its `ToolResult`. The second
    /// iteration's own text block must land AFTER that child, in document
    /// order: call, result, error child, text.
    ///
    /// Falsified by anchoring Step 6b's return at the result block instead
    /// of the error child it inserts.
    #[tokio::test]
    async fn a_failed_tool_calls_error_child_precedes_the_next_iterations_text() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("error-child-anchor").await);
                let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(vec![
                    // Iteration 1: a tool call that fails (unknown tool name),
                    // forcing a second round-trip.
                    vec![
                        StreamEvent::ToolUse {
                            id: "call_1".into(),
                            name: "nonexistent_tool".into(),
                            input: serde_json::json!({}),
                            signature: None,
                        },
                        StreamEvent::Done {
                            stop_reason: Some("tool_use".into()),
                            input_tokens: Some(10),
                            output_tokens: Some(5),
                            extra: None,
                        },
                    ],
                    // Iteration 2: final text, no more tool calls.
                    vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("done".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(20),
                            output_tokens: Some(3),
                            extra: None,
                        },
                    ],
                ]));

                let (documents, ctx) = drive_turn_with(provider, kernel.clone()).await;

                let blocks = documents.block_snapshots(ctx).expect("read blocks");
                let call = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::ToolCall)
                    .expect("tool call block must exist")
                    .id;
                let result = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::ToolResult)
                    .expect("tool result block must exist")
                    .id;
                let error_child = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::Error)
                    .expect("the failed call must author an error child")
                    .id;
                let next_text = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::Text && b.content == "done")
                    .expect("iteration 2's text block must exist")
                    .id;

                let ordered: Vec<_> = blocks.iter().map(|b| b.id).collect();
                let pos = |id: &kaijutsu_types::BlockId| ordered.iter().position(|x| x == id).unwrap();
                assert!(
                    pos(&call) < pos(&result)
                        && pos(&result) < pos(&error_child)
                        && pos(&error_child) < pos(&next_text),
                    "expected document order call, result, error child, text; \
                     got positions {:?}",
                    [pos(&call), pos(&result), pos(&error_child), pos(&next_text)]
                );
            })
            .await;
    }
}

#[cfg(test)]
mod authorship_tests {
    //! Verifies provider-output vs kernel-output block authorship.
    use super::*;
    use crate::block_store::DocumentKind;
    use crate::llm::{MockClient, Provider};
    use kaijutsu_types::SessionId;

    use crate::runtime::interrupt::ContextInterruptState;
    use crate::runtime::turn_state::ConversationCache;

    /// Drive one turn against a scripted Mock provider that emits a Thinking
    /// block, a Text block, and a tool call against a tool that doesn't
    /// exist — the dispatch failure still produces a durable ToolResult plus
    /// a structured Error child, the same shape `usage_tests` relies on —
    /// then a second iteration's final text closes the turn. Returns the
    /// documents store so the caller can inspect every block's author.
    async fn drive_turn_with_tool_call(kernel: Arc<Kernel>) -> (SharedBlockStore, ContextId, PrincipalId, PrincipalId) {
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let player = PrincipalId::new();
        let actor = PrincipalId::new();
        let after = documents
            .insert_block_as(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "write a phrase",
                Status::Done,
                ContentType::Plain,
                Some(player),
            )
            .unwrap();

        let provider = Arc::new(Provider::Mock(MockClient::new("unused").with_scripted_stream(
            vec![
                vec![
                    StreamEvent::ThinkingStart,
                    StreamEvent::ThinkingDelta("reasoning about it".into()),
                    StreamEvent::ThinkingEnd { signature: None },
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("checking a tool".into()),
                    StreamEvent::TextEnd,
                    StreamEvent::ToolUse {
                        id: "call_1".into(),
                        name: "nonexistent_tool".into(),
                        input: serde_json::json!({}),
                        signature: None,
                    },
                    StreamEvent::Done {
                        stop_reason: Some("tool_use".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ],
                vec![
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("done".into()),
                    StreamEvent::TextEnd,
                    StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(20),
                        output_tokens: Some(8),
                        extra: None,
                    },
                ],
            ],
        )));

        let kernel_db = kernel.kernel_db().clone();
        let conversation_cache = Arc::new(ConversationCache::new(8));
        let interrupt = ContextInterruptState::new();
        let tool_ctx = crate::ExecContext::new(
            player,
            ctx,
            std::path::PathBuf::from("/"),
            SessionId::new(),
            kernel.id(),
        ).with_actor(actor, Some(player));

        let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
        process_llm_stream(
            provider,
            documents.clone(),
            ctx,
            "mock-model".to_string(),
            kernel.clone(),
            kernel_db,
            vec![],
            after,
            "system".to_string(),
            Some(1024),
            None,
            StreamTimeouts::from_policy(kernel.timeouts()),
            SlotTunables::default(),
            conversation_cache,
            player,
            None,
            tool_ctx,
            interrupt,
            turn_lease,
            TurnOrigin::Autonomous,
            None,
        )
        .await;

        (documents, ctx, actor, player)
    }

    /// Provider output belongs to the performer; the prompt belongs to its requester.
    #[tokio::test]
    async fn provider_output_blocks_carry_the_performer_and_prompt_keeps_requester() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("authorship-provider").await);
                let (documents, ctx, actor, player) = drive_turn_with_tool_call(kernel).await;
                let blocks = documents.block_snapshots(ctx).unwrap();

                let thinking = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::Thinking)
                    .expect("thinking block inserted");
                assert_eq!(thinking.id.principal_id, actor);

                let text_blocks: Vec<_> = blocks
                    .iter()
                    .filter(|b| b.kind == BlockKind::Text && b.role == Role::Model)
                    .collect();
                assert!(!text_blocks.is_empty(), "at least one model text block");
                for t in &text_blocks {
                    assert_eq!(t.id.principal_id, actor);
                }

                let tool_call = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::ToolCall)
                    .expect("tool call block inserted");
                assert_eq!(tool_call.id.principal_id, actor);
                let prompt = blocks.iter().find(|b| b.role == Role::User).unwrap();
                assert_eq!(prompt.id.principal_id, player);
                assert_ne!(actor, player);
            })
            .await;
    }

    /// KERNEL-OUTPUT blocks (ToolResult, the structured tool Error) carry the
    /// system principal too — stamped directly at each site, never through
    /// `actor_principal`.
    #[tokio::test]
    async fn kernel_output_blocks_carry_the_system_principal() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("authorship-kernel").await);
                let (documents, ctx, _actor, _player) = drive_turn_with_tool_call(kernel).await;
                let blocks = documents.block_snapshots(ctx).unwrap();

                let tool_result = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::ToolResult)
                    .expect("tool result block inserted");
                assert_eq!(tool_result.id.principal_id, PrincipalId::system());

                let error_block = blocks
                    .iter()
                    .find(|b| b.kind == BlockKind::Error)
                    .expect("the nonexistent-tool dispatch produces a structured error block");
                assert_eq!(error_block.id.principal_id, PrincipalId::system());
            })
            .await;
    }


}

#[cfg(test)]
mod gate_resume_cache_eviction_tests {
    //! Regression for `ConversationCache::evict` after in-place gate-resume edits.
    use super::*;
    use crate::block_store::{BlockStore, DocumentKind};
    use crate::flows::{FlowBus, SharedBlockFlowBus};
    use crate::kernel_db::KernelDb;
    use crate::llm::{MockClient, Provider};
    use kaijutsu_types::{BlockId, SessionId};

    use crate::runtime::interrupt::ContextInterruptState;
    use crate::runtime::turn_state::ConversationCache;

    /// Drive one scripted turn against a caller-owned `documents` /
    /// `conversation_cache`, so a test can inspect what a *later* turn
    /// hydrates. Same shape as `usage_tests::drive_turn_with`, minus the
    /// kernel_db context/document seeding neither this test nor
    /// `error_child_anchor_tests::drive_turn_with` needs
    /// (`get_hydration_policy` returns `Ok(None)` for an unknown context,
    /// not an error).
    #[allow(clippy::too_many_arguments)]
    async fn drive_turn(
        provider: Provider,
        documents: &SharedBlockStore,
        ctx: ContextId,
        player: PrincipalId,
        kernel: &Arc<Kernel>,
        kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
        conversation_cache: Arc<ConversationCache>,
        after: BlockId,
    ) {
        let provider = Arc::new(provider);
        let interrupt = ContextInterruptState::new();
        let tool_ctx = crate::ExecContext::new(
            player,
            ctx,
            std::path::PathBuf::from("/"),
            SessionId::new(),
            kernel.id(),
        );
        let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
        process_llm_stream(
            provider,
            documents.clone(),
            ctx,
            "mock-model".to_string(),
            kernel.clone(),
            kernel_db,
            vec![],
            after,
            "system".to_string(),
            Some(1024),
            None,
            StreamTimeouts::from_policy(kernel.timeouts()),
            SlotTunables::default(),
            conversation_cache,
            player,
            None,
            tool_ctx,
            interrupt,
            turn_lease,
            TurnOrigin::Autonomous,
            None,
        )
        .await;
    }

    fn text_reply(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextStart,
            StreamEvent::TextDelta(text.to_string()),
            StreamEvent::TextEnd,
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
                input_tokens: Some(1),
                output_tokens: Some(1),
                extra: None,
            },
        ]
    }

    /// Documents + a context carrying a ToolCall/ToolResult pair already
    /// `Waiting` on "waiting on a human" — the shape a gated tool call
    /// leaves behind for the gate-resume driver to fill in.
    fn seed_waiting_pair() -> (SharedBlockStore, ContextId, PrincipalId, BlockId, BlockId) {
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
        let documents: SharedBlockStore =
            Arc::new(BlockStore::with_flows(PrincipalId::new(), bus));
        let ctx = ContextId::new();
        documents
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let player = PrincipalId::new();

        let user_block = documents
            .insert_block_as(
                ctx,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "run the migration",
                Status::Done,
                ContentType::Plain,
                Some(player),
            )
            .unwrap();
        let command_block = documents
            .insert_tool_call_as(
                ctx,
                None,
                Some(&user_block),
                "shell",
                serde_json::json!({"code": "echo hi"}),
                Some(TypesToolKind::Shell),
                Some(player),
                None,
                None,
            )
            .unwrap();
        let output_block = documents
            .insert_tool_result_as(
                ctx,
                &command_block,
                Some(&command_block),
                "waiting on a human",
                Status::Done,
                None,
                Some(TypesToolKind::Shell),
                Some(PrincipalId::system()),
                None,
            )
            .unwrap();
        documents
            .set_status(ctx, &output_block, Status::Waiting)
            .unwrap();
        documents
            .set_status(ctx, &command_block, Status::Waiting)
            .unwrap();

        (documents, ctx, player, command_block, output_block)
    }

    /// The gate-resume driver's in-place fill: the exact calls
    /// `run_into_blocks` (success) and `settle_pair_error` (failure) make on
    /// the pair's blocks.
    fn fill_pair_in_place(
        documents: &SharedBlockStore,
        ctx: ContextId,
        command_block: &BlockId,
        output_block: &BlockId,
    ) {
        documents
            .edit_text_as(
                ctx,
                output_block,
                0,
                "real output",
                "waiting on a human".len(),
                Some(PrincipalId::system()),
            )
            .unwrap();
        documents
            .set_status(ctx, output_block, Status::Done)
            .unwrap();
        documents
            .set_status(ctx, command_block, Status::Done)
            .unwrap();
    }

    #[tokio::test]
    async fn eviction_after_an_in_place_fill_makes_the_next_turn_hydrate_the_real_output() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let kernel = Arc::new(Kernel::new_ephemeral("gate-resume-evict").await);
                let (documents, ctx, player, command_block, output_block) = seed_waiting_pair();
                let kernel_db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
                let conversation_cache = Arc::new(ConversationCache::new(8));

                // Turn 1: hydrates cold, folds the Waiting pair into the cache.
                drive_turn(
                    Provider::Mock(
                        MockClient::new("unused").with_scripted_stream(vec![text_reply("ack")]),
                    ),
                    &documents,
                    ctx,
                    player,
                    &kernel,
                    kernel_db.clone(),
                    conversation_cache.clone(),
                    documents.last_block_id(ctx).unwrap(),
                )
                .await;

                // The approval lands: the driver settles the pair in place —
                // and, with the fix, evicts the cache.
                fill_pair_in_place(&documents, ctx, &command_block, &output_block);
                conversation_cache.evict(ctx);

                let followup = documents
                    .insert_block_as(
                        ctx,
                        None,
                        Some(&documents.last_block_id(ctx).unwrap()),
                        Role::User,
                        BlockKind::Text,
                        "did it work?",
                        Status::Done,
                        ContentType::Plain,
                        Some(player),
                    )
                    .unwrap();

                // Turn 2: must hydrate cold and see the real output.
                drive_turn(
                    Provider::Mock(
                        MockClient::new("unused").with_scripted_stream(vec![text_reply("yes")]),
                    ),
                    &documents,
                    ctx,
                    player,
                    &kernel,
                    kernel_db.clone(),
                    conversation_cache.clone(),
                    followup,
                )
                .await;

                let snapshot = conversation_cache.get_or_create(ctx).lock().await.snapshot();
                let rendered = format!("{snapshot:?}");
                assert!(
                    rendered.contains("real output"),
                    "the second turn must hydrate the settled output: {rendered}"
                );
                assert!(
                    !rendered.contains("waiting on a human"),
                    "eviction must drop the stale cached text: {rendered}"
                );
            })
            .await;
    }
}

#[cfg(test)]
mod lifetime_tests {
    // Existing fixture input still uses the production startup owner.
    async fn start_fixture_turn(
        kernel: &Arc<Kernel>,
        context_admission: crate::runtime::admission::ContextAdmission,
        after_block_id: &kaijutsu_types::BlockId,
        tool_ctx: crate::ExecContext,
        user_principal_id: PrincipalId,
        origin: TurnOrigin,
        continuation_epoch: Option<i64>,
    ) -> Result<(), String> {
        let context_id = context_admission.context();
        let lease = match continuation_epoch {
            Some(_) => kernel.turns().begin_if_idle(context_id)
                .ok_or("automatic continuation found another accepted turn")?,
            None => kernel.turns().begin(context_id),
        };
        let slot = kernel.reserve_runtime_slot()?;
        crate::runtime::turn_request::queue_startup(kernel, crate::runtime::turn_request::StartupRequest {
            admission: context_admission, lease,
            request: crate::runtime::turn_request::TurnRequest {
                context_id, after_block_id: *after_block_id, content: String::new(),
                principal_id: user_principal_id,
                continuation_epoch, score: None,
            },
            origin, session: tool_ctx.session_id, tool_ctx: Some(tool_ctx), submit: None, joins_live_turn: false,
        }, None, slot)?.await.map_err(|_| "turn preparation stopped before replying".to_string())?
    }

    use super::*;
    use crate::llm::MockClient;
    use kaijutsu_types::{BlockId, ContextState, SessionId};
    use crate::DocumentKind;
    use std::time::Duration;

    async fn fixture(mock: Option<MockClient>) -> (Arc<Kernel>, ContextId, BlockId, crate::ExecContext) {
        fixture_with_slots(mock, &[("model", "mock", "mock-model")]).await
    }

    async fn fixture_with_slots(
        mock: Option<MockClient>,
        slot_entries: &[(&str, &str, &str)],
    ) -> (Arc<Kernel>, ContextId, BlockId, crate::ExecContext) {
        let kernel = Arc::new(Kernel::new_ephemeral("turn-lifetime").await.with_timeouts(
            kaijutsu_types::TimeoutPolicy {
                llm_idle_timeout: Duration::from_millis(100),
                ..Default::default()
            },
        ));
        let context = ContextId::new();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        kernel.blocks().create_document(context, DocumentKind::Conversation, None).unwrap();
        {
            let db = kernel.kernel_db().lock();
            for (id, name) in [(actor, "performer"), (reviewer, "reviewer")] {
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: id, name: name.into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
            // The reviewer holds the performer's senpai.
            let senpai = ContextId::new();
            let ws = db.get_or_create_default_workspace(reviewer).unwrap();
            db.insert_context_with_document(&crate::ContextRow {
                context_id: senpai, label: Some("reviewer-seat".into()), system_prompt: None,
                context_state: ContextState::Live,
                created_at: 0, created_by: reviewer,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
            }, ws).unwrap();
            db.insert_context(&crate::ContextRow {
                context_id: context, label: None, system_prompt: None,
                context_state: ContextState::Live,
                created_at: 0, created_by: reviewer,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
            }).unwrap();
            db.update_performer(senpai, Some(reviewer)).unwrap();
            // The performer's slots give its context a `default` slot only
            // when a mock provider is wanted; without one the binding has
            // no model.
            if mock.is_some() {
                db.seed_test_slot_entries(actor, slot_entries).unwrap();
            }
            db.update_performer(context, Some(actor)).unwrap();
            db.set_context_senpai(context, Some(senpai)).unwrap();
        }
        if let Some(mock) = mock {
            kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
        }
        let after = kernel.blocks().insert_block_as(context, None, None, Role::User,
            BlockKind::Text, "answer", Status::Done, ContentType::Plain, Some(reviewer)).unwrap();
        let call = crate::ExecContext::new(reviewer, context, "/", SessionId::new(), kernel.id());
        (kernel, context, after, call)
    }

    /// A live context that has no context character, so nobody
    /// performs it.
    fn bare_context(kernel: &Kernel, creator: PrincipalId) -> ContextId {
        let context = ContextId::new();
        kernel.blocks().create_document(context, DocumentKind::Conversation, None).unwrap();
        let db = kernel.kernel_db().lock();
        let ws = db.get_or_create_default_workspace(creator).unwrap();
        db.insert_context_with_document(&crate::ContextRow {
            context_id: context, label: None, system_prompt: None,
            context_state: ContextState::Live,
            created_at: 0, created_by: creator,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
            demoted_at: None, paused_at: None, origin_host: None,
            performer: None, senpai_ctx: None, persona: None, board_id: None,
        }, ws).unwrap();
        context
    }

    fn call_with(
        stop: &str, input: u64, output: u64, extra: Option<crate::llm::UsageExtra>,
    ) -> Vec<crate::llm::StreamEvent> {
        vec![
            crate::llm::StreamEvent::TextStart,
            crate::llm::StreamEvent::TextDelta("words".into()),
            crate::llm::StreamEvent::TextEnd,
            crate::llm::StreamEvent::Done {
                stop_reason: Some(stop.into()), input_tokens: Some(input), output_tokens: Some(output), extra,
            },
        ]
    }

    fn claude_extra(read: u64, write: u64) -> Option<crate::llm::UsageExtra> {
        Some(crate::llm::UsageExtra::Claude(crate::llm::ClaudeUsageExtra {
            cache_read_input_tokens: read, cache_creation_input_tokens: write, cache_creation_1h_input_tokens: 0,
            ..Default::default()
        }))
    }

    /// Run one turn through the production startup and wait for it to end.
    async fn run_recorded_turn(
        script: Vec<Vec<crate::llm::StreamEvent>>,
    ) -> (Arc<Kernel>, ContextId, kaijutsu_types::TurnId) {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("unused").with_scripted_stream(script))).await;
        let mut ended = kernel.turn_flows().subscribe("turn.*");
        let lease = kernel.turns().begin(context);
        let turn_id = lease.id();
        spawn_admitted_turn(&kernel, context, &after, call.clone(), call.principal_id,
            TurnOrigin::Interactive, None, lease, kernel.admit_context(context).unwrap()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match ended.recv().await.unwrap().payload {
                    TurnFlow::Completed { .. } | TurnFlow::Failed { .. } => return,
                    _ => {}
                }
            }
        }).await.expect("the turn ends");
        (kernel, context, turn_id)
    }

    /// Every turn leaves a row naming who performed it and what answered, and
    /// the row sums the provider's RAW counts over all its calls. A Claude
    /// call's `input` excludes its cache tokens, so the row's input stays the
    /// provider's number while the `context_usage` gauge adds the cache back.
    #[tokio::test]
    async fn a_turn_records_provenance_and_the_summed_raw_claude_spend() {
        let (kernel, context, turn_id) = run_recorded_turn(vec![
            call_with("length", 10, 1024, claude_extra(1000, 200)),
            call_with("end_turn", 20, 5, claude_extra(1200, 0)),
        ]).await;
        let db = kernel.kernel_db().lock();
        let turn = db.get_turn(turn_id).unwrap().expect("the turn left a row");
        let performer = db.get_context(context).unwrap().unwrap().performer.unwrap();
        assert_eq!(turn.start.context_id, context);
        assert_eq!(turn.start.performer, performer);
        assert_eq!(turn.start.role, "model", "the turn ran on the context's model slot");
        assert_eq!((turn.start.provider.as_str(), turn.start.model.as_str()), ("mock", "mock-model"));
        assert!(turn.ended_at.is_some_and(|ended| ended >= turn.start.started_at));
        assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(
            (turn.llm_calls, turn.input_tokens, turn.output_tokens, turn.cache_read_tokens, turn.cache_write_tokens),
            (2, 30, 1029, 2200, 200),
        );
        let gauge = db.get_context_usage(context).unwrap().unwrap();
        assert_eq!(gauge.input_tokens, 20 + 1200, "the gauge is the last call, normalized");
        assert_eq!(db.context_turn_totals(context).unwrap().input_tokens, 30);
    }

    /// A call whose `Done` reports no token counts spent nothing we know of:
    /// it adds no call and no tokens to the turn's row, while a counted call
    /// beside it does.
    ///
    /// Falsified by a row that counts an uncounted call.
    #[tokio::test]
    async fn a_done_with_no_counts_adds_no_call_to_the_turn() {
        let uncounted = vec![
            crate::llm::StreamEvent::TextStart,
            crate::llm::StreamEvent::TextDelta("hi".into()),
            crate::llm::StreamEvent::TextEnd,
            crate::llm::StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None },
        ];
        let (kernel, _, turn_id) = run_recorded_turn(vec![uncounted]).await;
        let turn = kernel.kernel_db().lock().get_turn(turn_id).unwrap().unwrap();
        assert_eq!((turn.llm_calls, turn.input_tokens, turn.output_tokens), (0, 0, 0));
        assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
    }

    /// DeepSeek reports `input` with its cache hits already inside it, so the
    /// row keeps that number and records the hits beside it, uncounted twice.
    #[tokio::test]
    async fn a_turn_records_deepseek_input_as_reported() {
        let extra = Some(crate::llm::UsageExtra::OpenAiCompat(crate::llm::OpenAiCompatUsageExtra {
            prompt_cache_hit_tokens: 1000, prompt_cache_miss_tokens: 100, reasoning_tokens: 50,
            prompt_cache_write_tokens: 0, ..Default::default()
        }));
        let (kernel, context, turn_id) = run_recorded_turn(vec![call_with("end_turn", 1100, 80, extra)]).await;
        let db = kernel.kernel_db().lock();
        let turn = db.get_turn(turn_id).unwrap().unwrap();
        assert_eq!(
            (turn.input_tokens, turn.output_tokens, turn.cache_read_tokens, turn.cache_write_tokens, turn.reasoning_tokens),
            (1100, 80, 1000, 0, 50),
        );
        assert_eq!(db.get_context_usage(context).unwrap().unwrap().input_tokens, 1100);
    }

    #[test]
    fn raw_usage_keeps_each_providers_own_input() {
        use crate::llm::{ClaudeUsageExtra, OpenAiCompatUsageExtra, UsageExtra};
        let claude = raw_usage(Some(10), Some(5), &Some(UsageExtra::Claude(ClaudeUsageExtra {
            cache_read_input_tokens: 1000, cache_creation_input_tokens: 200, cache_creation_1h_input_tokens: 150,
            ..Default::default() })));
        assert_eq!(claude, crate::RawUsage { input: 10, output: 5, cache_read: 1000, cache_write: 200, cache_write_1h: 150, reasoning: 0 });
        let deepseek = raw_usage(Some(1100), Some(5), &Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
            prompt_cache_hit_tokens: 1000, prompt_cache_miss_tokens: 100, reasoning_tokens: 7, prompt_cache_write_tokens: 0, ..Default::default() })));
        assert_eq!(deepseek, crate::RawUsage { input: 1100, output: 5, cache_read: 1000, cache_write: 0, cache_write_1h: 0, reasoning: 7 });
        let alibaba = raw_usage(Some(3019), Some(104), &Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
            prompt_cache_hit_tokens: 1024, prompt_cache_miss_tokens: 1995, reasoning_tokens: 0, prompt_cache_write_tokens: 1500, ..Default::default() })));
        assert_eq!(alibaba, crate::RawUsage { input: 3019, output: 104, cache_read: 1024, cache_write: 1500, cache_write_1h: 0, reasoning: 0 });
        assert_eq!(raw_usage(None, None, &None), crate::RawUsage::default());
    }

    /// A turn whose start cannot be recorded does not run: the refusal names
    /// the record, and no provider call is made.
    #[tokio::test]
    async fn a_turn_whose_record_cannot_start_is_refused() {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("unused").with_scripted_stream(vec![]))).await;
        let lease = kernel.turns().begin(context);
        let performer = kernel.kernel_db().lock().get_context(context).unwrap().unwrap().performer.unwrap();
        kernel.kernel_db().lock().begin_turn(&crate::TurnStart {
            turn_id: lease.id(), context_id: context, performer, role: "default".into(),
            provider: "mock".into(), model: "mock-model".into(), started_at: 1,
        }).unwrap();
        let error = spawn_admitted_turn(&kernel, context, &after, call.clone(), call.principal_id,
            TurnOrigin::Interactive, None, lease, kernel.admit_context(context).unwrap()).await.unwrap_err();
        assert!(error.contains("turn record"), "{error}");
        assert!(!kernel.turn_in_flight(context));
    }

    /// A count that cannot be written fails the turn and says why, where the
    /// transcript and the failure event both carry it.
    #[tokio::test]
    async fn a_turn_whose_spend_cannot_be_recorded_fails_loudly() {
        let (kernel, context, after, call) = fixture(Some(
            MockClient::new("unused").with_scripted_stream(vec![call_with("end_turn", 10, 5, None)]))).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let mut failed = kernel.turn_flows().subscribe("turn.*");
        let lease = kernel.turns().begin(context);
        let turn_id = lease.id();
        spawn_admitted_turn(&kernel, context, &after, call.clone(), call.principal_id,
            TurnOrigin::Interactive, None, lease, kernel.admit_context(context).unwrap()).await.unwrap();
        // The row is closed under the running turn, so its first count has nowhere to land.
        kernel.kernel_db().lock().finish_turn(turn_id, 1, "end_turn").unwrap();
        drop(held);
        let error = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let TurnFlow::Failed { error, .. } = failed.recv().await.unwrap().payload { return error; }
            }
        }).await.expect("the turn fails");
        // The failed count and the failed close each say so.
        assert_eq!(error.matches("turn record").count(), 2, "{error}");
        assert!(kernel.blocks().block_snapshots(context).unwrap().iter()
            .any(|b| b.status == Status::Error && b.content.contains("turn record")), "the transcript carries it");
    }

    #[tokio::test]
    async fn dropped_prompt_preparation_wait_keeps_its_live_turn() {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("owned preparation"))).await;
        let admission = kernel.admit_context(context).unwrap();
        let held = kernel.llm().write().await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let mut startup = Box::pin(start_fixture_turn(&kernel, admission,
            &after, call.clone(), call.principal_id, TurnOrigin::Interactive, None));
        assert!(futures::poll!(&mut startup).is_pending());
        assert!(kernel.turn_in_flight(context), "accepted preparation owns its turn before provider selection");
        drop(startup);
        drop(held);
        tokio::time::timeout(Duration::from_secs(3), completed.recv()).await
            .expect("caller drop must not discard accepted preparation").unwrap();
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(kernel.blocks().block_snapshots(context).unwrap().iter().any(|block|
            block.role == Role::Model && block.content == "owned preparation" && block.status == Status::Done));
        assert!(!kernel.turn_in_flight(context));
    }

    #[tokio::test]
    async fn shutdown_settles_prompt_preparation_without_provider_selection() {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("must not start"))).await;
        let admission = kernel.admit_context(context).unwrap();
        let held = kernel.llm().write().await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let mut startup = Box::pin(start_fixture_turn(&kernel, admission,
            &after, call.clone(), call.principal_id, TurnOrigin::Interactive, None));
        assert!(futures::poll!(&mut startup).is_pending());
        tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await.unwrap().unwrap();
        let error = tokio::time::timeout(Duration::from_secs(1), startup).await
            .expect("shutdown owns pending preparation").unwrap_err();
        assert!(error.contains("shut down"), "{error}");
        let event = tokio::time::timeout(Duration::from_secs(1), completed.recv()).await.unwrap().unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed {
            origin: TurnOrigin::Interactive, reason: TurnStopReason::Cancelled { immediate: true }, .. }));
        assert!(!kernel.turn_in_flight(context));
        drop(held);
    }

    #[tokio::test]
    async fn hard_interrupt_settles_prompt_preparation_without_provider_selection() {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("must not start"))).await;
        let held = kernel.llm().write().await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let mut startup = Box::pin(start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(),
            &after, call.clone(), call.principal_id, TurnOrigin::Interactive, None));
        assert!(futures::poll!(&mut startup).is_pending());
        assert!(kernel.turns().interrupt(context, true));
        assert!(tokio::time::timeout(Duration::from_secs(1), startup).await.unwrap().is_err());
        let event = tokio::time::timeout(Duration::from_secs(1), completed.recv()).await.unwrap().unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, .. }));
        assert!(!kernel.turn_in_flight(context));
        kernel.shutdown_runtime_worker().await.unwrap();
        drop(held);
    }

    #[tokio::test]
    async fn accepted_model_preparation_can_finish_after_archive() {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("accepted answer"))).await;
        let held = kernel.llm().write().await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let startup = start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(),
            &after, call.clone(), call.principal_id, TurnOrigin::Interactive, None);
        tokio::pin!(startup);
        assert!(futures::poll!(&mut startup).is_pending(), "provider preparation is paused after admission");
        kernel.kernel_db().lock().archive_context(context).unwrap();
        drop(held);
        startup.await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), completed.recv()).await.unwrap().unwrap();
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(kernel.blocks().block_snapshots(context).unwrap().iter().any(|block|
            block.role == Role::Model && block.content == "accepted answer" && block.status == Status::Done));
        assert!(kernel.kernel_db().lock().get_context(context).unwrap().unwrap().is_archived());
    }

    #[tokio::test]
    async fn context_interrupt_cancels_all_queued_turns() {
        // Any provider entry panics: both turns must cancel while the lock is held.
        let (kernel, context, after, call) = fixture(Some(
            MockClient::new("").with_scripted_stream(vec![]))).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        for _ in 0..2 {
            start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
                call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        }
        assert_eq!(kernel.turns().active_count(context), 2);
        assert!(kernel.turns().interrupt(context, true));
        for _ in 0..2 {
            let event = tokio::time::timeout(Duration::from_secs(3), completed.recv()).await
                .expect("every queued turn must observe interruption").unwrap();
            assert!(matches!(event.payload, TurnFlow::Completed {
                reason: TurnStopReason::Cancelled { immediate: true }, ..
            }));
        }
        assert!(!kernel.turn_in_flight(context));
        assert!(completed.try_recv().is_none());
        drop(held);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn score_turn_keeps_its_admitted_target_and_validates_its_seed() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        use kaijutsu_hyoushigi::{Disposition, Fallback, FallbackReason, Readiness, TickClock};
        use kaijutsu_types::{Tick, TrackId};
        for changed_seed in [false, true] {
            let (kernel, context, after, call) = fixture(Some(MockClient::new("X:1\nK:C\nCDEF|\n"))).await;
            let track = TrackId::new("score-admission").unwrap();
            let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let TurnAdmission::Accepted { turn_id, work_id: Some(work) } = kernel.request_turn(TurnRequest {
                context_id: context, after_block_id: after.clone(), content: String::new(),
                principal_id: call.principal_id, continuation_epoch: None,
                score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
            }).unwrap() else { panic!("score admission must return its work ID") };
            assert_eq!(timeline.lock().status(work).unwrap().started_at, Some(Tick::ZERO));
            let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
            assert_eq!(event.payload.turn_id(), turn_id);
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    {
                        let mut tl = timeline.lock();
                        tl.advance_to(Tick::new(4));
                        if tl.status(work).unwrap().readiness == Readiness::Ready { break; }
                        assert_ne!(tl.status(work).unwrap().readiness, Readiness::Failed, "{:?}", tl.status(work));
                    }
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            if changed_seed { kernel.blocks().set_excluded(context, &after, true).unwrap(); }
            let mut tl = timeline.lock();
            tl.advance_to(Tick::new(9));
            let status = tl.status(work).unwrap();
            assert_eq!(status.start, Tick::new(10));
            assert_eq!(status.attempt, 1);
            if changed_seed {
                assert!(matches!(status.disposition, Some(Disposition::Fallback { reason: FallbackReason::InvalidBasis, .. })));
                assert!(tl.committed().is_empty());
            } else {
                assert!(matches!(status.disposition, Some(Disposition::Committed { .. })));
                assert_eq!(tl.committed().len(), 1);
            }
            drop(tl);
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    /// Timed turns end with `MaxTokens` at the first output ceiling without continuing.
    #[tokio::test]
    async fn a_timed_turn_ends_at_its_first_output_ceiling() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        use kaijutsu_hyoushigi::{Fallback, TickClock};
        use kaijutsu_types::{Tick, TrackId};
        let truncated = vec![
            StreamEvent::TextStart,
            StreamEvent::TextDelta("X:1\nK:C\nCD".into()),
            StreamEvent::TextEnd,
            StreamEvent::Done {
                stop_reason: Some("length".into()),
                input_tokens: Some(10),
                output_tokens: Some(1024),
                extra: None,
            },
        ];
        let (kernel, context, after, call) = fixture(Some(
            MockClient::new("unused").with_scripted_stream(vec![truncated]),
        ))
        .await;
        let track = TrackId::new("timed-ceiling").unwrap();
        let _timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let TurnAdmission::Accepted { .. } = kernel.request_turn(TurnRequest {
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
            score: Some(crate::hyoushigi::model::ScoreIntent {
                track, start: Tick::new(10), fallback: Fallback::Skip,
            }),
        }).unwrap() else { panic!("score admission must be accepted") };

        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv())
            .await.unwrap().unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed {
            reason: TurnStopReason::MaxTokens, .. }), "{:?}", event.payload);
        assert!(
            !kernel.blocks().block_snapshots(context).unwrap().iter()
                .any(|block| block.kind == BlockKind::Notification),
            "a beat's turn is not continued, so it gets no notice"
        );
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn score_capacity_and_cancellation_belong_to_one_turn() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        use kaijutsu_hyoushigi::{Fallback, TickClock, Timeline};
        use kaijutsu_types::{Tick, TrackId};
        let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![]))).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let track = TrackId::new("bounded-score").unwrap();
        let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
        *timeline.lock() = Timeline::with_capacity(TickClock::default(), std::num::NonZeroUsize::new(1).unwrap());
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let request = TurnRequest {
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
            score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
        };
        let TurnAdmission::Accepted { turn_id, work_id: Some(work) } = kernel.request_turn(request.clone()).unwrap()
            else { panic!("expected score admission") };
        let TurnAdmission::Accepted { turn_id: other, .. } = kernel.request_turn(TurnRequest { score: None, ..request.clone() }).unwrap()
            else { panic!("expected ordinary admission") };
        assert!(kernel.request_turn(request).unwrap_err().contains("capacity"));
        assert_eq!(kernel.turns().active_count(context), 2);
        assert!(timeline.lock().cancel(work));
        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert_eq!(event.payload.turn_id(), turn_id);
        assert_eq!(kernel.turns().active_count(context), 1, "score cancellation must leave the unrelated queued turn alive");
        assert!(kernel.turns().interrupt(context, true));
        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert_eq!(event.payload.turn_id(), other);
        assert_eq!(timeline.lock().future_len(), 0);
        assert!(!kernel.turn_in_flight(context));
        drop(held);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn score_is_never_placed_when_runtime_admission_is_closed() {
        use super::super::turn_request::TurnRequest;
        use kaijutsu_hyoushigi::{Fallback, TickClock};
        use kaijutsu_types::{Tick, TrackId};
        let (kernel, context, after, call) = fixture(None).await;
        let track = TrackId::new("closed-runtime").unwrap();
        let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(kernel.request_turn(TurnRequest {
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
            score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
        }).is_err());
        assert_eq!(timeline.lock().future_len(), 0);
        assert!(timeline.lock().statuses().is_empty(), "a refused reservation must place nothing on the timeline");
        assert!(!kernel.turn_in_flight(context));
    }

    #[tokio::test]
    async fn score_malformed_output_is_quarantined_with_anchored_feedback() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        use kaijutsu_hyoushigi::{Fallback, Readiness, TickClock};
        use kaijutsu_types::{Tick, TrackId};
        let (kernel, context, after, call) = fixture(Some(MockClient::new("this is not music"))).await;
        let track = TrackId::new("bad-score").unwrap();
        let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let TurnAdmission::Accepted { work_id: Some(work), .. } = kernel.request_turn(TurnRequest {
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
            score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
        }).unwrap() else { panic!("expected score admission") };
        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let TurnFlow::Completed { output_block_id: Some(output), .. } = event.payload else { panic!("model output") };
        let block = kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
        assert!(block.excluded, "malformed output must not teach the next turn its bad notation");
        let errors: Vec<_> = kernel.blocks().block_snapshots(context).unwrap().into_iter()
            .filter(|b| b.kind == BlockKind::Error).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].parent_id, Some(output));
        assert_eq!(errors[0].id.principal_id, output.principal_id);
        timeline.lock().advance_to(Tick::new(4));
        assert_eq!(timeline.lock().status(work).unwrap().readiness, Readiness::Failed);
        timeline.lock().advance_to(Tick::new(10));
        assert!(timeline.lock().committed().is_empty());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn score_deadline_cancels_a_queued_turn_without_rescheduling_it() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        use kaijutsu_hyoushigi::{Disposition, Fallback, FallbackReason, TickClock};
        use kaijutsu_types::{Tick, TrackId};
        let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![]))).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let track = TrackId::new("missed-score").unwrap();
        let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let TurnAdmission::Accepted { work_id: Some(work), .. } = kernel.request_turn(TurnRequest {
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
            score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
        }).unwrap() else { panic!("expected score admission") };
        timeline.lock().advance_to(Tick::new(10));
        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }));
        assert!(!kernel.turn_in_flight(context));
        {
            let mut tl = timeline.lock();
            tl.advance_to(Tick::new(100));
            assert!(matches!(tl.status(work).unwrap().disposition,
                Some(Disposition::Fallback { reason: FallbackReason::DeadlineMissed, .. })));
            assert!(tl.committed().is_empty());
            assert_eq!(tl.future_len(), 0);
        }
        drop(held);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn headless_turn_ids_survive_queuing_and_cancellation() {
        use super::super::turn_request::TurnRequest;
        let (kernel, context, after, call) = fixture(Some(
            MockClient::new("").with_scripted_stream(vec![]))).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let mut events = kernel.turn_flows().subscribe("turn.*");
        let mut ids = std::collections::HashSet::new();
        for _ in 0..2 {
            kernel.request_turn(TurnRequest {
                score: None,
                context_id: context, after_block_id: after.clone(), content: String::new(),
                principal_id: call.principal_id, continuation_epoch: None,
            }).unwrap();
            let requested = serde_json::to_value(events.try_recv().unwrap().payload).unwrap();
            let id = requested["Requested"]["turn_id"].as_str()
                .expect("admission must identify its own turn").to_owned();
            assert!(ids.insert(id), "overlapping turns must have distinct IDs");
        }
        assert_eq!(kernel.turns().active_count(context), 2);
        kernel.turns().interrupt(context, true);
        for _ in 0..2 {
            let event = tokio::time::timeout(Duration::from_secs(3), events.recv()).await.unwrap().unwrap();
            assert!(matches!(event.payload, TurnFlow::Completed {
                reason: TurnStopReason::Cancelled { immediate: true }, ..
            }), "{:?}", event.payload);
            let completed = serde_json::to_value(event.payload).unwrap();
            assert!(ids.remove(completed["Completed"]["turn_id"].as_str().unwrap()),
                "terminal event must identify exactly one admitted turn");
        }
        assert!(ids.is_empty());
        assert!(!kernel.turn_in_flight(context));
        drop(held);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_before_headless_startup_settles_the_admitted_id() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        let (kernel, context, after, call) = fixture(None).await;
        // Hold the whole pool before it can poll admission.
        let releases = crate::kj::test_helpers::park_runtime_pool(&kernel).await;
        let mut events = kernel.turn_flows().subscribe("turn.*");
        let TurnAdmission::Accepted { turn_id: id, .. } = kernel.request_turn(TurnRequest {
            score: None,
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
        }).unwrap() else { panic!("explicit request must be admitted") };
        assert_eq!(events.try_recv().unwrap().payload.turn_id(), id);
        kernel.stop_runtime_worker();
        drop(releases);
        kernel.shutdown_runtime_worker().await.unwrap();
        let event = events.try_recv().expect("accepted startup must settle during shutdown");
        assert_eq!(event.payload.turn_id(), id);
        assert!(matches!(event.payload, TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, .. }));
        assert!(!kernel.turn_in_flight(context));
        assert!(events.try_recv().is_none());
    }

    #[tokio::test]
    async fn headless_startup_failure_follows_requested_and_releases_ownership() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        let (kernel, context, after, call) = fixture(None).await;
        let mut events = kernel.turn_flows().subscribe("turn.*");
        let admission = kernel.request_turn(TurnRequest {
            score: None,
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
        }).unwrap();
        let TurnAdmission::Accepted { turn_id: admitted_id, .. } = admission else { panic!("turn was not admitted") };
        let first = events.recv().await.unwrap();
        assert!(matches!(first.payload, TurnFlow::Requested { .. }));
        assert_eq!(first.payload.turn_id(), admitted_id);
        let requested = serde_json::to_value(first.payload).unwrap();
        let id = requested["Requested"]["turn_id"].as_str().expect("startup owns an admitted turn ID");
        let last = tokio::time::timeout(Duration::from_secs(3), events.recv()).await
            .expect("startup refusal must reach observers").unwrap();
        assert!(matches!(last.payload, TurnFlow::Failed { .. }));
        assert_eq!(serde_json::to_value(last.payload).unwrap()["Failed"]["turn_id"], id);
        assert!(!kernel.turn_in_flight(context));
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(events.try_recv().is_none());
    }

    /// A submit to a context with no performer is refused before anything
    /// commits: the draft stays as typed, and no user or error block lands.
    /// The caller's "it failed" is then the whole truth.
    #[tokio::test]
    async fn a_submit_without_a_performer_is_refused_before_the_input_commits() {
        let (kernel, _performed, _after, call) = fixture(Some(MockClient::new(""))).await;
        let player = call.principal_id;
        let context = bare_context(&kernel, player);
        kernel.blocks().edit_draft(context, player, 0, "keep me", 0).unwrap();
        let landed = kernel.blocks().non_draft_snapshots(context).unwrap().len();

        let error = crate::runtime::prompt::submit(&kernel, context, player, SessionId::new(),
            crate::runtime::prompt::PromptSource::Draft { edge: None }).await.unwrap_err().to_string();
        assert!(error.contains("No performer assigned"), "{error}");
        let draft = kernel.blocks().draft_block(context, player).unwrap().expect("the draft survives");
        assert_eq!(draft.content, "keep me");
        assert_eq!(kernel.blocks().non_draft_snapshots(context).unwrap().len(), landed, "nothing landed");

        let error = crate::runtime::prompt::submit(&kernel, context, player, SessionId::new(),
            crate::runtime::prompt::PromptSource::Text { content: "typed".into() }).await.unwrap_err().to_string();
        assert!(error.contains("No performer assigned"), "{error}");
        assert_eq!(kernel.blocks().non_draft_snapshots(context).unwrap().len(), landed, "nothing landed");
        assert!(!kernel.turn_in_flight(context));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Once the input commits, the submit has happened: a turn that then
    /// fails to start is reported once in the transcript and as
    /// `TurnFlow::Failed`, and the submit returns the input's block.
    #[tokio::test]
    async fn a_turn_that_fails_after_the_input_commits_still_returns_the_input() {
        let (kernel, context, _after, call) = fixture(None).await;
        let mut flows = kernel.turn_flows().subscribe("turn.*");
        let block = crate::runtime::prompt::submit(&kernel, context, call.principal_id, SessionId::new(),
            crate::runtime::prompt::PromptSource::Text { content: "landed".into() }).await
            .expect("the input landed, so the submit succeeded");

        let failed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let TurnFlow::Failed { .. } = flows.recv().await.unwrap().payload {
                    return;
                }
            }
        }).await;
        assert!(failed.is_ok(), "observers learn the turn failed");
        let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
        assert!(blocks.iter().any(|b| b.id == block && b.content == "landed"));
        let errors: Vec<_> = blocks.iter().filter(|b| b.status == Status::Error).map(|b| &b.content).collect();
        assert_eq!(errors.len(), 1, "one record of the failed startup: {errors:?}");
        assert!(errors[0].contains("runs no model"), "{errors:?}");
        assert!(errors[0].contains("kj character model set") && errors[0].contains("kj context rotate"),
            "the error's summary says how to give the character a model: {errors:?}");
        assert!(!kernel.turn_in_flight(context));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A context with a senpai but no performer names the missing
    /// performer, not the reviewer walk that cannot start without one, and
    /// a headless turn's transcript carries the same text, once.
    #[tokio::test]
    async fn a_context_without_a_performer_names_the_missing_performer() {
        let (kernel, _performed, _after, call) = fixture(Some(MockClient::new(""))).await;
        let context = bare_context(&kernel, call.principal_id);
        let after = kernel.blocks().insert_block_as(context, None, None, Role::User,
            BlockKind::Text, "answer", Status::Done, ContentType::Plain, Some(call.principal_id)).unwrap();
        let error = spawn_admitted_turn(&kernel, context, &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None, kernel.turns().begin(context),
            kernel.admit_context(context).unwrap()).await.unwrap_err();
        assert!(error.contains("No performer assigned"), "{error}");
        assert!(!error.contains("no reviewer"), "{error}");

        // A headless request has no submit to refuse up front, so startup
        // records the refusal (`turn_request::report_failure`).
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        let mut flows = kernel.turn_flows().subscribe("turn.*");
        let admission = kernel.request_turn(TurnRequest {
            score: None,
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
        }).unwrap();
        assert!(matches!(admission, TurnAdmission::Accepted { .. }));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let TurnFlow::Failed { .. } = flows.recv().await.unwrap().payload {
                    return;
                }
            }
        }).await.expect("the refused turn is reported");
        let recorded = kernel.blocks().block_snapshots(context).unwrap().into_iter()
            .filter(|block| block.status == Status::Error && block.content.contains("No performer assigned"))
            .count();
        assert_eq!(recorded, 1, "the refusal is recorded in the transcript once");
        assert!(!kernel.turn_in_flight(context));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn accepted_inference_survives_signoff_and_a_new_explicit_epoch() {
        for signoff in [true, false] {
            let (kernel, context, after, call) = fixture(Some(MockClient::new("accepted answer"))).await;
            let session = kernel.turns().conversations().get_or_create(context);
            let held = session.lock().await;
            let mut events = kernel.turn_flows().subscribe("turn.*");
            start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
                call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
            {
                let db = kernel.kernel_db().lock();
                let now = kaijutsu_types::now_millis() as i64;
                if signoff { db.sign_off_continuation(context, now).unwrap(); }
                else { db.begin_continuation(context, now).unwrap(); }
            }
            drop(held);
            let terminal = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let event = events.recv().await.unwrap();
                    if matches!(event.payload, TurnFlow::Completed { .. } | TurnFlow::Failed { .. }) { break event.payload; }
                }
            }).await.unwrap();
            assert!(matches!(terminal, TurnFlow::Completed { output_block_id: Some(_), .. }), "{signoff}: {terminal:?}");
            let unstamped: bool = kernel.kernel_db().lock().conn_for_ledger().query_row(
                "SELECT last_request_at IS NULL FROM context_continuations WHERE context_id=?1",
                [context.as_bytes().as_slice()], |row| row.get(0),
            ).unwrap();
            assert!(unstamped, "an old turn cannot refresh a closed or newer window");
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    #[tokio::test]
    async fn automatic_admission_leaves_an_existing_turn_in_charge() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        let (kernel, context, after, call) = fixture(None).await;
        let existing = kernel.turns().begin(context);
        let mut events = kernel.turn_flows().subscribe("turn.*");
        assert_eq!(kernel.request_turn(TurnRequest {
            score: None,
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: Some(1),
        }).unwrap(), TurnAdmission::AlreadyActive);
        assert_eq!(kernel.turns().active_count(context), 1);
        assert!(events.try_recv().is_none());
        drop(existing);
        assert!(!kernel.turn_in_flight(context));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A context with no `model` slot has no model. The turn refuses before
    /// any provider work, naming the character and the fix, even with a
    /// provider registered and a `distill` slot that could answer.
    ///
    /// Falsified by a turn that falls back to any registered provider or to
    /// another slot.
    #[tokio::test]
    async fn a_turn_whose_context_has_no_model_slot_refuses_naming_the_fix() {
        let (kernel, context, _after, call) = fixture(None).await;
        kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(MockClient::new("unused"))));
        let successor = ContextId::new();
        kernel.blocks().create_document(successor, DocumentKind::Conversation, None).unwrap();
        {
            let db = kernel.kernel_db().lock();
            let performer = db.get_context(context).unwrap().unwrap().performer.unwrap();
            // A character with a distill slot and no model.
            db.seed_test_slots(performer, "mock", "mock-model", &["distill"]).unwrap();
            let ws = db.get_or_create_default_workspace(performer).unwrap();
            db.insert_context_with_document(&crate::ContextRow {
                context_id: successor, label: None, system_prompt: None,
                context_state: ContextState::Live, created_at: 0, created_by: performer,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
            }, ws).unwrap();
            let senpai = db.senpai_of(context).unwrap();
            db.write_context_character(successor, performer, senpai, None).unwrap();
        }
        let after = kernel.blocks().insert_block_as(successor, None, None, Role::User,
            BlockKind::Text, "answer", Status::Done, ContentType::Plain, Some(call.principal_id)).unwrap();
        let error = start_fixture_turn(&kernel, kernel.admit_context(successor).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap_err();
        assert!(error.contains("performer"), "names the character: {error}");
        assert!(error.contains("has no model"), "says what is missing: {error}");
        assert!(error.contains("kj character model set") && error.contains("<backend>/<model>") && error.contains("kj context rotate"), "names the fix: {error}");
        assert!(kernel.kernel_db().lock().list_turns(successor, 5).unwrap().is_empty(), "no turn was recorded");
    }

    #[tokio::test]
    async fn rejected_startup_leaves_no_interrupt() {
        let (kernel, context, after, call) = fixture(None).await;
        let error = start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap_err();
        assert!(error.contains("runs no model"), "{error}");
        assert!(kernel.turns().active_count(context) == 0, "no task owns this interrupt");
        assert!(!kernel.turn_in_flight(context));
    }

    #[tokio::test]
    async fn accepted_turn_survives_submitting_localset() {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("durable answer"))).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let local = tokio::task::LocalSet::new();
        local.run_until(start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None)).await.unwrap();
        assert!(kernel.turn_in_flight(context));
        drop(local);
        drop(held);
        let event = tokio::time::timeout(Duration::from_secs(3), completed.recv()).await
            .expect("accepted turn must outlive its submitter").unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed { output_block_id: Some(_), .. }));
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(!kernel.turn_in_flight(context));
        assert!(kernel.turns().active_count(context) == 0);
        assert!(completed.try_recv().is_none());
    }

    #[tokio::test]
    async fn shutdown_joins_cancelled_turn_and_removes_interrupt() {
        let mock = MockClient::new("").with_scripted_stream(vec![vec![]]).hangs_when_exhausted();
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
                call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await
                .expect("shutdown must drain accepted turns").unwrap();
        }).await;
        assert!(!kernel.turn_in_flight(context), "shutdown left a live turn");
        assert!(kernel.turns().active_count(context) == 0);
        assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, ..
        })));
        assert!(completed.try_recv().is_none());
    }

    #[tokio::test]
    async fn interrupted_stream_settles_only_the_blocks_owned_by_its_turn() {
        use super::super::turn_request::TurnRequest;
        for (ending, thinking) in ["panic", "error", "eof", "cancel"].into_iter().flat_map(|ending| [false, true].map(|thinking| (ending, thinking))) {
            let partial = if thinking { "unfinished thought" } else { "unfinished text" };
            let mut events = vec![
                StreamEvent::TextStart, StreamEvent::TextDelta("finished text".into()), StreamEvent::TextEnd,
                StreamEvent::ToolUse { id: "not-run".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
            ];
            events.extend(if thinking { [StreamEvent::ThinkingStart, StreamEvent::ThinkingDelta(partial.into())] }
                else { [StreamEvent::TextStart, StreamEvent::TextDelta(partial.into())] });
            if ending == "error" { events.push(StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider broke"))); }
            let mock = MockClient::new("").with_scripted_stream(vec![events]);
            let mock = match ending {
                "panic" => mock.panics_when_exhausted(), "cancel" => mock.hangs_when_exhausted(), _ => mock,
            };
            let (kernel, context, after, call) = fixture(Some(mock)).await;
            // A context may contain another writer and an approval awaiting an answer.
            let other = kernel.blocks().insert_block_as(context, None, Some(&after), Role::Model,
                BlockKind::Text, "another writer", Status::Running, ContentType::Plain, Some(PrincipalId::new())).unwrap();
            let waiting = kernel.blocks().insert_block_as(context, None, Some(&other), Role::Model,
                BlockKind::ToolCall, "waiting for review", Status::Waiting, ContentType::Plain, Some(PrincipalId::new())).unwrap();
            let mut failed = kernel.turn_flows().subscribe("turn.failed");
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            kernel.request_turn(TurnRequest {
                context_id: context, after_block_id: after, content: String::new(), principal_id: call.principal_id,
                continuation_epoch: None, score: None,
            }).unwrap();
            if ending == "cancel" {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if kernel.blocks().block_snapshots(context).unwrap().iter().any(|b| b.content == partial) { break; }
                        tokio::task::yield_now().await;
                    }
                }).await.unwrap();
                assert!(kernel.turns().interrupt(context, true));
                let event = tokio::time::timeout(Duration::from_secs(3), completed.recv()).await.unwrap().unwrap();
                assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }));
            } else {
                let event = tokio::time::timeout(Duration::from_secs(3), async {
                    tokio::select! { event = failed.recv() => event, event = completed.recv() => event }
                }).await.unwrap().unwrap();
                assert!(matches!(event.payload, TurnFlow::Failed { .. }), "{ending}: {:?}", event.payload);
            }
            let blocks = kernel.blocks().block_snapshots(context).unwrap();
            let unfinished: Vec<_> = blocks.iter().filter(|b| ["unfinished thought", "unfinished text"].contains(&b.content.as_str())
                || b.tool_use_id.as_deref() == Some("not-run")).collect();
            assert_eq!(unfinished.len(), 2, "{ending}: missing partial output");
            for block in unfinished {
                assert_eq!(block.status, Status::Error, "{ending}: orphan {}", block.id);
            }
            assert_eq!(blocks.iter().find(|b| b.content == "finished text").unwrap().status, Status::Done);
            assert_eq!(kernel.blocks().get_block_snapshot(context, &other).unwrap().unwrap().status, Status::Running);
            assert_eq!(kernel.blocks().get_block_snapshot(context, &waiting).unwrap().unwrap().status, Status::Waiting);
            let shutdown = kernel.shutdown_runtime_worker().await;
            assert_eq!(shutdown.is_err(), ending == "panic");
            assert!(!kernel.turn_in_flight(context));
        }
    }

    #[tokio::test]
    async fn tool_write_refusal_stops_execution_or_provider_continuation() {
        use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
            KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingTool {
            id: InstanceId,
            calls: Arc<AtomicUsize>,
            documents: SharedBlockStore,
            reject_settlement: bool,
        }
        #[async_trait::async_trait]
        impl McpServerLike for CountingTool {
            fn instance_id(&self) -> &InstanceId { &self.id }
            async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
                Ok(vec![KernelTool { instance: self.id.clone(), name: "count".into(), description: None,
                    input_schema: serde_json::json!({"type": "object"}) }])
            }
            async fn call_tool(&self, _: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.reject_settlement { self.documents.arm_accept_fault(1); }
                Ok(KernelToolResult::text("required tool output"))
            }
            fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
                tokio::sync::broadcast::channel(1).1
            }
        }
        for refused in ["result", "call", "settlement"] {
            let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
            let first = vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()];
            let mock = MockClient::new("").with_scripted_stream(vec![first,
                vec![StreamEvent::TextStart, StreamEvent::TextDelta("continued past lost result".into()), StreamEvent::TextEnd, done()]]);
            let (kernel, context, after, call) = fixture(Some(mock)).await;
            let calls = Arc::new(AtomicUsize::new(0));
            let instance = InstanceId::new("count-test");
            kernel.broker().register(Arc::new(CountingTool { id: instance.clone(), calls: calls.clone(),
                documents: kernel.blocks().clone(), reject_settlement: refused == "settlement" }), InstancePolicy::default()).await.unwrap();
            kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
            crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
            let session = kernel.turns().conversations().get_or_create(context);
            let held = session.lock().await;
            let mut terminal = kernel.turn_flows().subscribe("turn.*");
            start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(), call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
            kernel.blocks().arm_accept_fault(match refused { "call" => 1, "result" => 2, _ => 0 });
            drop(held);
            let event = tokio::time::timeout(Duration::from_secs(3), terminal.recv()).await.unwrap().unwrap().payload;
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(refused == "settlement"), "refused={refused}: must create durable pair before execution");
            let TurnFlow::Failed { error, .. } = event else { panic!("refused={refused}: {event:?}") };
            assert!(error.contains("Could not persist model output") && error.contains("injected acceptance refusal"), "{error}");
            let blocks = kernel.blocks().block_snapshots(context).unwrap();
            assert!(!blocks.iter().any(|block| block.status == Status::Running || block.content == "continued past lost result"));
            assert!(!blocks.iter().any(|block| block.kind == BlockKind::ToolResult && (block.status == Status::Done || !block.is_error)), "a refused result cannot look complete or hydrate as success");
            kernel.shutdown_runtime_worker().await.unwrap();
            assert!(terminal.try_recv().is_none());
        }
    }

    #[tokio::test]
    async fn waiting_model_result_requires_its_ask_link_before_publication() {
        use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
            KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
        struct PendingTool { id: InstanceId }
        #[async_trait::async_trait]
        impl McpServerLike for PendingTool {
            fn instance_id(&self) -> &InstanceId { &self.id }
            async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
                Ok(vec![KernelTool { instance: self.id.clone(), name: "pending".into(), description: None,
                    input_schema: serde_json::json!({"type": "object"}) }])
            }
            async fn call_tool(&self, _: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
                Err(crate::mcp::McpError::refused_gate(kaijutsu_types::RefusalKind::Pending,
                    "pending", Some(kaijutsu_types::AskRef { request_id: "missing-ask".into(), status: kaijutsu_types::AskStatus::Pending }), "waiting"))
            }
            fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
                tokio::sync::broadcast::channel(1).1
            }
        }
        let (kernel, context, anchor, call) = fixture(None).await;
        let instance = InstanceId::new("pending-test");
        kernel.broker().register(Arc::new(PendingTool { id: instance.clone() }), InstancePolicy::default()).await.unwrap();
        kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
        let lease = kernel.turns().begin(context);
        let id = kernel.blocks().insert_tool_call_as(context, None, Some(&anchor), "pending", serde_json::json!({}),
            Some(TypesToolKind::Builtin), Some(call.actor_id), Some("pending-call".into()), None).unwrap();
        lease.track_block(id);
        let placed = place_running_result(kernel.blocks(), context, id, id, "pending-call", &lease).unwrap();
        let result = dispatch_recorded_tool_result(kernel.blocks(), context, &kernel, "pending", &serde_json::json!({}),
            &call, tokio_util::sync::CancellationToken::new(), &ContextInterruptState::new(), id, placed).await;
        assert!(result.is_err(), "failed ask linkage cannot acknowledge a waiting result");
        let db = kernel.blocks().db().unwrap().clone();
        let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let restored = crate::block_store::BlockStore::with_db(db, workspace, PrincipalId::system());
        restored.load_from_db().unwrap();
        assert!(!restored.block_snapshots(context).unwrap().iter().any(|block| block.status == Status::Waiting));
    }

    #[tokio::test]
    async fn a_model_tool_call_preserves_the_shell_projection() {
        use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
            KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
        struct EnvelopeTool { id: InstanceId, tool_call: Arc<std::sync::Mutex<Option<BlockId>>> }
        #[async_trait::async_trait]
        impl McpServerLike for EnvelopeTool {
            fn instance_id(&self) -> &InstanceId { &self.id }
            async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
                Ok(vec![KernelTool { instance: self.id.clone(), name: "envelope".into(), description: None,
                    input_schema: serde_json::json!({"type": "object"}) }])
            }
            async fn call_tool(&self, _: KernelCallParams, call: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
                assert!(call.publishes_pair, "model dispatch must declare its publication owner to the broker");
                *self.tool_call.lock().unwrap() = call.tool_call;
                let mut envelope = ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Done);
                envelope.stdout = "\x1b[31mred\x1b[0m".into();
                envelope.exit_code = Some(0);
                envelope.data = Some(serde_json::json!({"phase": 3}));
                Ok(KernelToolResult::text(envelope.to_value().to_string()))
            }
            fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
                tokio::sync::broadcast::channel(1).1
            }
        }
        let (kernel, context, after, call) = fixture(None).await;
        let instance = InstanceId::new("envelope-test");
        let tool_call = Arc::new(std::sync::Mutex::new(None));
        kernel.broker().register(Arc::new(EnvelopeTool { id: instance.clone(), tool_call: tool_call.clone() }), InstancePolicy::default()).await.unwrap();
        kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
        let lease = kernel.turns().begin(context);
        let id = kernel.blocks().insert_tool_call_as(context, None, Some(&after), "envelope", serde_json::json!({}),
            Some(TypesToolKind::Builtin), Some(call.actor_id), Some("envelope-call".into()), None).unwrap();
        lease.track_block(id);
        let placed = place_running_result(kernel.blocks(), context, id, id, "envelope-call", &lease).unwrap();
        let (result, anchor) = dispatch_recorded_tool_result(kernel.blocks(), context, &kernel, "envelope", &serde_json::json!({}),
            &call, lease.interrupt().cancel.clone(), &lease.interrupt(), id, placed).await.unwrap();
        assert_eq!(*tool_call.lock().unwrap(), Some(id), "the broker is told which model call it answers");
        let named = tool_call.lock().unwrap().expect("model dispatch names its call to the broker");
        let named = kernel.blocks().get_block_snapshot(context, &named).unwrap().unwrap();
        assert_eq!((named.kind, named.tool_name.as_deref()), (kaijutsu_types::BlockKind::ToolCall, Some("envelope")));
        assert!(!result.is_error);
        // The model reads the clean output with the facts rendered below it;
        // `data` the output does not show is one (`ShellEnvelope::model_text`).
        assert_eq!(result.content, "red\n[data] {\"phase\":3}");
        let block = kernel.blocks().get_block_snapshot(context, &anchor).unwrap().unwrap();
        assert_eq!(block.content, "red");
        assert_eq!(block.model_content.as_deref(), Some(result.content.as_str()));
        let record = ShellEnvelope::from_tool_result(block.shell_envelope.as_deref().unwrap()).unwrap();
        assert_eq!(record.data, Some(serde_json::json!({"phase": 3})));
        assert_eq!(record.stdout, "", "the record does not store the output a second time");
        assert_eq!(block.status, Status::Done);
        assert!(!block.style_spans.is_empty());
        assert!(block.provenance.is_some());
        assert!(!block.is_error);
        assert_eq!(lease.settle_blocks(kernel.blocks()).unwrap(), 0);
    }

    /// `make_pending_shell_receipt` reads the model's raw, unparsed call
    /// arguments to decide whether a pending gate ask should mint a
    /// background operation receipt — it cannot see `ShellParams`'s serde
    /// default, only the JSON the model actually sent. Omitting
    /// `run_in_background` must be treated the same as sending
    /// `run_in_background: false` (both mean "wait for completion" under the
    /// default): neither mints a receipt, and the caller's own Waiting
    /// content and status pass through untouched. Only an explicit
    /// `run_in_background: true` mints one.
    ///
    /// Falsified by comparing the parsed value against `Some(false)` instead
    /// of defaulting a missing key to `false`, which is the bug this default
    /// change introduced and this test pins shut.
    #[tokio::test]
    async fn make_pending_shell_receipt_matches_the_shell_params_default() {
        use approval_ledger::types::{NewAsk, Origin};
        let (kernel, context, _after, call) = fixture(None).await;
        let documents = kernel.blocks().clone();
        let reviewer = PrincipalId::new();
        for (label, args, should_mint) in [
            ("omitted", serde_json::json!({"command": "echo x"}), false),
            ("explicit false", serde_json::json!({"command": "echo x", "run_in_background": false}), false),
            ("explicit true", serde_json::json!({"command": "echo x", "run_in_background": true}), true),
        ] {
            // A real durable ask — `start_shell_operation`'s link step looks
            // it up by id, so a fabricated string fails before the
            // wait/background branch under test is even reached.
            let ask_id = approval_ledger::ask::create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: call.actor_id.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: call.principal_id.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: format!("pending shell call ({label})"), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some("echo x".into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            let mut content = "unmodified pending refusal text".to_string();
            let mut is_error = false;
            let mut status = Status::Waiting;
            make_pending_shell_receipt(
                &kernel, &documents, context, &call, "shell", &args.to_string(),
                Some(&ask_id), &mut content, &mut is_error, &mut status,
            );
            if should_mint {
                assert_eq!(status, Status::Done, "{label}: an explicit background call must mint a receipt: {content}");
                assert!(content.contains("operation"), "{label}: {content}");
            } else {
                assert_eq!(status, Status::Waiting, "{label}: a call that waits by default must not mint a receipt");
                assert_eq!(content, "unmodified pending refusal text", "{label}: content must pass through untouched");
                assert!(!is_error, "{label}");
            }
        }
    }

    #[tokio::test]
    async fn tool_write_failure_cancels_and_joins_its_sibling_result() {
        use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
            KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
        struct PairedTools {
            id: InstanceId,
            entered: tokio::sync::Notify,
            documents: SharedBlockStore,
        }
        #[async_trait::async_trait]
        impl McpServerLike for PairedTools {
            fn instance_id(&self) -> &InstanceId { &self.id }
            async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
                Ok(["fault", "pending"].iter().map(|name| KernelTool { instance: self.id.clone(),
                    name: (*name).into(), description: None, input_schema: serde_json::json!({"type": "object"}) }).collect())
            }
            async fn call_tool(&self, params: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
                if params.tool == "pending" {
                    self.entered.notify_one();
                    std::future::pending().await
                } else {
                    self.entered.notified().await;
                    self.documents.arm_accept_fault(1);
                    Ok(KernelToolResult::text("result whose persistence fails"))
                }
            }
            fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
                tokio::sync::broadcast::channel(1).1
            }
        }
        let events = vec![
            StreamEvent::ToolUse { id: "fault-call".into(), name: "fault".into(), input: serde_json::json!({}), signature: None },
            StreamEvent::ToolUse { id: "pending-call".into(), name: "pending".into(), input: serde_json::json!({}), signature: None },
            StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None },
        ];
        let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![events]))).await;
        let instance = InstanceId::new("paired-tools");
        kernel.broker().register(Arc::new(PairedTools { id: instance.clone(), entered: Default::default(),
            documents: kernel.blocks().clone() }), InstancePolicy::default()).await.unwrap();
        kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
        let mut failures = kernel.turn_flows().subscribe("turn.failed");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(), call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), failures.recv()).await.expect("fault must interrupt the pending sibling").unwrap();
        let blocks = kernel.blocks().block_snapshots(context).unwrap();
        let sibling = blocks.iter().find(|block| block.kind == BlockKind::ToolResult
            && block.tool_use_id.as_deref() == Some("pending-call")).unwrap();
        assert_eq!(sibling.status, Status::Error);
        assert!(sibling.is_error);
        assert!(sibling.content.to_lowercase().contains("cancel"), "join sibling settlement rather than only sweeping its empty block: {}", sibling.content);
        assert!(!blocks.iter().any(|block| block.status == Status::Running));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn tool_panic_settles_its_pair_and_cancels_the_call() {
        use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
            KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
        use tokio_util::sync::CancellationToken;
        struct PanickingTool {
            id: InstanceId,
            cancel: Arc<parking_lot::Mutex<Option<CancellationToken>>>,
        }
        #[async_trait::async_trait]
        impl McpServerLike for PanickingTool {
            fn instance_id(&self) -> &InstanceId { &self.id }
            async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
                Ok(vec![KernelTool { instance: self.id.clone(), name: "explode".into(), description: None,
                    input_schema: serde_json::json!({"type": "object"}) }])
            }
            async fn call_tool(&self, _: KernelCallParams, _: &CallContext, cancel: CancellationToken) -> McpResult<KernelToolResult> {
                *self.cancel.lock() = Some(cancel);
                panic!("controlled tool panic");
            }
            fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
                tokio::sync::broadcast::channel(1).1
            }
        }
        let events = vec![StreamEvent::ToolUse { id: "call-panic".into(), name: "explode".into(), input: serde_json::json!({}), signature: None },
            StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None }];
        let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![events]))).await;
        let cancel = Arc::new(parking_lot::Mutex::new(None));
        let instance = InstanceId::new("panic-test");
        kernel.broker().register(Arc::new(PanickingTool { id: instance.clone(), cancel: cancel.clone() }), InstancePolicy::default()).await.unwrap();
        kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
        let mut failures = kernel.turn_flows().subscribe("turn.failed");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), failures.recv()).await.unwrap().unwrap();
        let blocks = kernel.blocks().block_snapshots(context).unwrap();
        let pair: Vec<_> = blocks.iter().filter(|b| b.tool_use_id.as_deref() == Some("call-panic")).collect();
        assert_eq!(pair.len(), 2, "call and result are both owned");
        assert!(pair.iter().all(|b| b.status == Status::Error));
        assert!(cancel.lock().as_ref().unwrap().is_cancelled(), "panic must stop its outstanding call");
        assert!(kernel.shutdown_runtime_worker().await.is_err());
    }

    #[tokio::test]
    async fn provider_panic_publishes_failure_and_fails_worker() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        for headless in [false, true] {
            let mock = MockClient::new("").with_scripted_stream(vec![]);
            let (kernel, context, after, call) = fixture(Some(mock)).await;
            let mut failed = kernel.turn_flows().subscribe("turn.failed");
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let mut requested = kernel.turn_flows().subscribe("turn.requested");
            let turn_id = if headless {
                let TurnAdmission::Accepted { turn_id: id, .. } = kernel.request_turn(TurnRequest {
                    score: None,
                    context_id: context, after_block_id: after, content: String::new(),
                    principal_id: call.principal_id, continuation_epoch: None,
                }).unwrap() else { panic!("explicit request must be admitted") };
                assert_eq!(requested.try_recv().unwrap().payload.turn_id(), id);
                id
            } else {
                let lease = kernel.turns().begin(context);
                let id = lease.id();
                spawn_admitted_turn(&kernel, context, &after, call.clone(),
                    call.principal_id, TurnOrigin::Interactive, None, lease, kernel.admit_context(context).unwrap()).await.unwrap();
                id
            };
            let event = tokio::time::timeout(Duration::from_secs(3), failed.recv()).await
                .expect("a panicked turn must announce failure").unwrap();
            assert_eq!(event.payload.turn_id(), turn_id);
            assert!(matches!(event.payload, TurnFlow::Failed { ref error, .. } if error.contains("Model turn panicked")));
            assert!(kernel.shutdown_runtime_worker().await.is_err(), "panic must reach shutdown owner");
            assert!(!kernel.turn_in_flight(context));
            assert_eq!(kernel.turns().active_count(context), 0);
            assert!(failed.try_recv().is_none(), "startup must not report the stream panic a second time");
            assert!(completed.try_recv().is_none());
        }
    }
    #[tokio::test]
    async fn stopped_worker_refuses_turn_without_leaving_state() {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("unused"))).await;
        kernel.shutdown_runtime_worker().await.unwrap();
        let error = start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap_err();
        assert!(error.contains("shut down"), "{error}");
        assert!(!kernel.turn_in_flight(context));
        assert!(kernel.turns().active_count(context) == 0);
    }

    #[tokio::test]
    async fn shutdown_cancels_a_turn_waiting_for_the_conversation_lock() {
        // Any inference would panic: cancellation must win before provider entry.
        let mock = MockClient::new("").with_scripted_stream(vec![]);
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await
            .expect("queued turn must cancel without acquiring the held lock").unwrap();
        drop(held);
        assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, ..
        })));
        assert!(!kernel.turn_in_flight(context));
        assert!(kernel.turns().active_count(context) == 0);
    }

    #[tokio::test]
    async fn shutdown_drains_an_open_provider_stream() {
        let mock = MockClient::new("").with_scripted_stream(vec![vec![
            StreamEvent::TextStart, StreamEvent::TextDelta("stream entered".into()),
        ]]).hangs_when_exhausted();
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if kernel.blocks().block_snapshots(context).unwrap().iter()
                    .any(|block| block.role == Role::Model && block.content == "stream entered") { break; }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }).await.expect("provider must enter before shutdown");
        tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await
            .expect("shutdown must drain the cancelled provider").unwrap();
        assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, ..
        })));
        assert!(!kernel.turn_in_flight(context));
        assert!(kernel.turns().active_count(context) == 0);
        assert!(completed.try_recv().is_none());
    }

    #[tokio::test]
    async fn shutdown_cancels_provider_connection_before_it_opens() {
        let mut mock = MockClient::new("must not finish connecting");
        mock.stream_start_delay = Duration::from_secs(5);
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let started: bool = kernel.kernel_db().lock().conn_for_ledger().query_row(
                    "SELECT last_request_at IS NOT NULL FROM context_continuations WHERE context_id = ?1",
                    rusqlite::params![context.as_bytes().as_slice()], |row| row.get(0),
                ).unwrap();
                if started { break; }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }).await.expect("provider connection must start before shutdown");
        tokio::time::timeout(Duration::from_millis(500), kernel.shutdown_runtime_worker()).await
            .expect("shutdown must cancel provider connection, not wait for it to open").unwrap();
        assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, ..
        })));
        assert!(!kernel.turn_in_flight(context));
        assert!(kernel.turns().active_count(context) == 0);
    }

    /// The agentic loop has no per-turn iteration cap: a turn that chains far
    /// more tool rounds than the old 50-iteration Collaborative cap still
    /// ends with `EndTurn`, not a halt message. `ROUNDS` is chosen well past
    /// that retired cap so the test is a meaningful regression guard, not a
    /// coincidence of timing.
    #[tokio::test]
    async fn agentic_loop_runs_past_the_old_collaborative_iteration_cap() {
        use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
            KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
        struct PokeTool { id: InstanceId }
        #[async_trait::async_trait]
        impl McpServerLike for PokeTool {
            fn instance_id(&self) -> &InstanceId { &self.id }
            async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
                Ok(vec![KernelTool { instance: self.id.clone(), name: "poke".into(), description: None,
                    input_schema: serde_json::json!({"type": "object"}) }])
            }
            async fn call_tool(&self, _: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
                Ok(KernelToolResult::text("poked"))
            }
            fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
                tokio::sync::broadcast::channel(1).1
            }
        }
        const ROUNDS: usize = 60;
        let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
        let mut script: Vec<Vec<StreamEvent>> = (0..ROUNDS).map(|i| vec![
            StreamEvent::ToolUse { id: format!("poke-{i}"), name: "poke".into(), input: serde_json::json!({}), signature: None },
            done(),
        ]).collect();
        script.push(vec![
            StreamEvent::TextStart,
            StreamEvent::TextDelta("done after many rounds".into()),
            StreamEvent::TextEnd,
            done(),
        ]);
        let mock = MockClient::new("").with_scripted_stream(script);
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let instance = InstanceId::new("iteration-cap-probe");
        kernel.broker().register(Arc::new(PokeTool { id: instance.clone() }), InstancePolicy::default()).await.unwrap();
        kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(20), completed.recv()).await
            .expect(&format!("a turn with no iteration cap must still finish after {ROUNDS} tool rounds"))
            .unwrap();
        match event.payload {
            TurnFlow::Completed { reason, .. } => {
                assert_eq!(reason, TurnStopReason::EndTurn, "{ROUNDS} tool rounds must not trip an iteration cap");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        let blocks = kernel.blocks().block_snapshots(context).unwrap();
        assert!(
            !blocks.iter().any(|b| b.content.contains("Maximum tool iterations") || b.content.contains("Paused after")),
            "no halt-message block should be written when the loop has no cap"
        );
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    // Input submitted while a turn runs joins after a tool round or final inference.

    async fn submit_text(kernel: &Arc<Kernel>, context: ContextId, principal: PrincipalId, text: &str) -> BlockId {
        crate::runtime::prompt::submit(kernel, context, principal, SessionId::new(),
            crate::runtime::prompt::PromptSource::Text { content: text.into() }).await.unwrap()
    }

    /// Bind `context` to `builtin.file` and the `shell` facade, with the
    /// builtin servers registered as production does.
    async fn bind_file_and_shell(kernel: &Arc<Kernel>, context: ContextId) {
        kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
            .await.unwrap();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::Instance(crate::mcp::InstanceId::new("builtin.file")));
        binding.grant(crate::mcp::Capability::Facade("shell".into()));
        kernel.broker().set_binding(context, binding).await.unwrap();
    }

    fn load(kernel: &Kernel, context: ContextId, instance: &str, tools: &[&str]) {
        let payload = crate::mcp::loaded::load_payload(
            &crate::mcp::InstanceId::new(instance), tools.iter().map(|t| t.to_string()).collect());
        kernel.blocks().insert_notification_block_as(context, None, &payload, "load", None).unwrap();
    }

    /// The request offers the bound tools the context loaded, and no others,
    /// and the load itself is not a message.
    #[tokio::test]
    async fn a_request_carries_only_the_loaded_tools() {
        let (mock, tools) = MockClient::new("ack").recording_tools();
        let (mock, sent) = mock.recording_sent_messages();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        bind_file_and_shell(&kernel, context).await;
        load(&kernel, context, "builtin.file", &["read"]);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

        assert_eq!(tools.lock().as_slice(), &[vec!["read".to_string()]]);
        let wire = serde_json::to_string(&sent.lock()[0]).unwrap();
        assert!(!wire.contains("tool_loaded"), "a load is not hydrated: {wire}");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A context bound to tools with none loaded (one made before loading
    /// existed) refuses its turn and says how to recover.
    #[tokio::test]
    async fn a_bound_context_with_nothing_loaded_refuses_its_turn() {
        let (mock, tools) = MockClient::new("ack").recording_tools();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        bind_file_and_shell(&kernel, context).await;
        // A load of a tool the binding no longer grants counts for nothing.
        load(&kernel, context, "builtin.notes", &["notes"]);
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

        assert!(tools.lock().is_empty(), "no request was sent");
        let error = kernel.blocks().block_snapshots(context).unwrap().into_iter()
            .find(|b| b.kind == BlockKind::Error).expect("the refusal is recorded");
        let detail = error.error.as_ref().and_then(|e| e.detail.clone()).unwrap_or_default();
        assert!(detail.contains("bound to 9 tools and has none loaded"), "{detail}");
        assert!(detail.contains("kj context rotate") && detail.contains("kj tool load -c"), "{detail}");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A context whose loaded tools are all on an instance that is not
    /// running refuses its turn and names the instance, rather than running
    /// with no tools.
    #[tokio::test]
    async fn loaded_tools_on_an_absent_instance_refuse_the_turn() {
        let (mock, tools) = MockClient::new("ack").recording_tools();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::Tool { instance: crate::mcp::InstanceId::new("external.desk"), tool: "status".into() });
        kernel.broker().set_binding(context, binding).await.unwrap();
        load(&kernel, context, "external.desk", &["status"]);
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

        assert!(tools.lock().is_empty(), "no request was sent");
        let error = kernel.blocks().block_snapshots(context).unwrap().into_iter()
            .find(|b| b.kind == BlockKind::Error).expect("the refusal is recorded");
        let detail = error.error.as_ref().and_then(|e| e.detail.clone()).unwrap_or_default();
        assert!(detail.contains("external.desk") && detail.contains("not running"), "{detail}");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Pending watch changes land in one kernel notice just before the next prompt.
    #[tokio::test]
    async fn waiting_watch_changes_go_before_the_next_prompt_once() {
        let (mock, sent) = MockClient::new("ack").recording_sent_messages();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        {
            let db = kernel.kernel_db().lock();
            db.add_path_watch(context, "/w/AGENTS.md", "/h/AGENTS.md", call.principal_id).unwrap();
            db.record_path_event("/h/AGENTS.md", true, 1, true).unwrap();
            db.record_path_event("/h/AGENTS.md", true, 2, false).unwrap();
        }
        assert!(!kernel.turn_in_flight(context), "a waiting change starts no turn");
        let go = submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

        let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
        let at = blocks.iter().position(|b| b.id == go).unwrap();
        let notice = &blocks[at - 1];
        assert!(crate::llm::hydrate::is_kernel_instruction(notice), "{notice:?}");
        assert_eq!(notice.content.lines().count(), 2, "a heading and one line per watch: {}", notice.content);
        assert!(notice.content.starts_with("Watched files changed since the last prompt:\n- /w/AGENTS.md: changed once, last "),
            "{}", notice.content);
        let wire = serde_json::to_string(&sent.lock()[0]).unwrap();
        assert!(wire.contains("/w/AGENTS.md: changed once"), "the model reads the notice: {wire}");
        assert!(kernel.kernel_db().lock().pending_watches(context).unwrap().is_empty(), "delivery resets the watch");

        submit_text(&kernel, context, call.principal_id, "again").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let notices = kernel.blocks().non_draft_snapshots(context).unwrap().iter()
            .filter(|b| b.content.starts_with("Watched files changed")).count();
        assert_eq!(notices, 1, "a prompt with nothing new carries no notice");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A submitted draft also lands after the notice.
    #[tokio::test]
    async fn a_submitted_draft_follows_the_watch_notice() {
        let (kernel, context, _after, call) = fixture(Some(MockClient::new("ack"))).await;
        let player = call.principal_id;
        kernel.blocks().edit_draft(context, player, 0, "typed", 0).unwrap();
        {
            let db = kernel.kernel_db().lock();
            db.add_path_watch(context, "/w/a", "/h/a", player).unwrap();
            db.record_path_event("/h/a", false, 1, true).unwrap();
        }
        let block = crate::runtime::prompt::submit(&kernel, context, player, SessionId::new(),
            crate::runtime::prompt::PromptSource::Draft { edge: None }).await.unwrap();
        let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
        let at = blocks.iter().position(|b| b.id == block).unwrap();
        assert!(blocks[at - 1].content.ends_with("; it no longer exists"), "{:?}", blocks[at - 1]);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    fn done(stop: &str) -> StreamEvent {
        StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: Some(1), output_tokens: Some(1), extra: None }
    }

    fn text_reply(text: &str) -> Vec<StreamEvent> {
        vec![StreamEvent::TextStart, StreamEvent::TextDelta(text.into()), StreamEvent::TextEnd, done("end_turn")]
    }

    fn wire(messages: &[LlmMessage]) -> serde_json::Value {
        serde_json::to_value(messages).unwrap()
    }

    /// Assert two wires match, naming the first message that differs.
    fn assert_same_wire(replayed: &[LlmMessage], sent: &[LlmMessage]) {
        let (replayed, sent) = (wire(replayed), wire(sent));
        let (replayed, sent) = (replayed.as_array().unwrap(), sent.as_array().unwrap());
        if let Some(i) = (0..replayed.len().max(sent.len())).find(|&i| replayed.get(i) != sent.get(i)) {
            let brief = |messages: &[serde_json::Value]| messages.iter()
                .map(|m| m.to_string().chars().take(160).collect::<String>()).collect::<Vec<_>>().join("\n  ");
            panic!("message {i} differs\nreplayed:\n  {}\nsent:\n  {}", brief(replayed), brief(sent));
        }
    }

    /// What a fresh hydration of the whole log would send.
    fn rehydrated(kernel: &Kernel, context: ContextId) -> Vec<LlmMessage> {
        let mut mailbox = crate::ConversationMailbox::new();
        mailbox.catch_up(&kernel.blocks().block_snapshots(context).unwrap());
        mailbox.snapshot()
    }

    fn user_text(message: &LlmMessage) -> Option<&str> {
        match (&message.role, &message.content) {
            (crate::llm::Role::User, crate::llm::MessageContent::Text(text)) => Some(text),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_note_sent_during_a_tool_round_joins_the_next_request() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
                input: serde_json::json!({}), signature: None }, done("tool_use")],
            text_reply("ack"),
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        submit_text(&kernel, context, call.principal_id, "a note").await;
        hold.release.notify_one();

        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::EndTurn, .. }), "{event:?}");
        assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
            "a note the live turn accepted must not queue a turn of its own");
        assert!(!kernel.turn_in_flight(context));

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2, "one tool round, then one inference that carries the note");
        let request = &sent[1];
        assert_eq!(user_text(request.last().unwrap()), Some("a note"), "{request:#?}");
        assert!(matches!(&request[request.len() - 2].content, crate::llm::MessageContent::Blocks(blocks)
            if matches!(blocks.first(), Some(crate::llm::ContentBlock::ToolResult { .. }))),
            "the note follows the tool round's results: {request:#?}");

        // The durable log hydrates to the same wire the turn sent.
        let mut expected = request.clone();
        expected.push(LlmMessage::assistant("ack"));
        assert_same_wire(&rehydrated(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn a_note_sent_during_the_final_inference_continues_the_turn() {
        let mut first = vec![StreamEvent::ThinkingStart, StreamEvent::ThinkingDelta("mulling".into()),
            StreamEvent::ThinkingEnd { signature: Some("sig".into()) }];
        first.extend(text_reply("working"));
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![first, text_reply("ack")])
            .recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        submit_text(&kernel, context, call.principal_id, "a note").await;
        hold.release.notify_one();

        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let TurnFlow::Completed { reason: TurnStopReason::EndTurn, output_block_id: Some(output), .. } = event.payload else {
            panic!("expected a completed turn with output, got {event:?}");
        };
        let output = kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
        assert_eq!(output.content, "ack", "the turn's output is its final say, after the note");
        assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
            "a note the live turn accepted must not queue a turn of its own");

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2, "the note earns the turn one more inference");
        let request = &sent[1];
        assert_eq!(user_text(request.last().unwrap()), Some("a note"), "{request:#?}");
        let mut expected = request.clone();
        expected.push(LlmMessage::assistant("ack"));
        assert_same_wire(&rehydrated(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A turn that is interrupted or fails leaves a system notice after its
    /// partial reply, so the next turn does not read the old prompt as
    /// unanswered and the reply as finished.
    #[tokio::test]
    async fn a_turn_that_ends_without_a_reply_leaves_a_notice() {
        for (ending, partial) in [("cancel", true), ("cancel", false), ("error", true), ("error", false)] {
            let mut events = Vec::new();
            if partial {
                events.extend([StreamEvent::TextStart, StreamEvent::TextDelta("half an answer".into())]);
            }
            if ending == "error" {
                events.push(StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider fell over")));
            }
            let mock = MockClient::new("").with_scripted_stream(vec![events]);
            let mock = if ending == "cancel" { mock.hangs_when_exhausted() } else { mock };
            let (mock, sent) = mock.recording_sent_messages();
            let (kernel, context, _after, call) = fixture(Some(mock)).await;
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let mut failed = kernel.turn_flows().subscribe("turn.failed");
            submit_text(&kernel, context, call.principal_id, "go").await;
            if ending == "cancel" {
                tokio::time::timeout(Duration::from_secs(5), async {
                    // The submit replies before startup, so the interrupt
                    // waits for the model call the notice is about.
                    while sent.lock().is_empty()
                        || (partial && !kernel.blocks().block_snapshots(context).unwrap().iter().any(|b| b.content == "half an answer"))
                    {
                        tokio::task::yield_now().await;
                    }
                }).await.unwrap();
                assert!(kernel.turns().interrupt(context, true));
                tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
            } else {
                tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
            }
            let history = rehydrated(&kernel, context);
            let notice = history.last().unwrap();
            assert_eq!(notice.role, crate::llm::Role::System, "{ending} partial={partial}: {history:#?}");
            let expected = if ending == "cancel" {
                "[The previous turn was interrupted before it finished. It gave no complete reply; do not resume it unless asked.]"
            } else {
                "[The previous turn failed before it finished: LLM stream error: protocol: provider fell over. It gave no complete reply; do not resume it unless asked.]"
            };
            assert_eq!(notice.as_text(), Some(expected));
            let mut before = &history[history.len() - 2];
            if ending == "error" {
                assert_eq!(before.role, crate::llm::Role::System, "the stream error is a kernel fact: {history:#?}");
                assert!(before.as_text().unwrap().contains("provider fell over"));
                before = &history[history.len() - 3];
            }
            if partial {
                assert_eq!(before.role, crate::llm::Role::Assistant, "{history:#?}");
                assert!(serde_json::to_string(before).unwrap().contains("half an answer"));
            } else {
                assert!(before.role != crate::llm::Role::Assistant, "{history:#?}");
            }
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    /// A provider's refusal reaches a person as a plain stream error in the
    /// provider's own words, and reaches the model only as a neutral notice
    /// that lets the next message carry on. The error block stays in the log
    /// and out of the model's history.
    #[tokio::test]
    async fn a_refusal_shows_people_the_providers_words_and_tells_the_model_only_to_carry_on() {
        let refusal = StreamEvent::Error(crate::llm::StreamError::new(
            crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "This content was flagged for possible risk."));
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal], text_reply("carrying on")])
            .recording_sent_messages();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

        let blocks = kernel.blocks().block_snapshots(context).unwrap();
        let error = blocks.iter().find(|b| b.kind == BlockKind::Error).expect("the refusal leaves an error block");
        assert!(error.content.starts_with("stream error: ") && error.content.contains("flagged for possible risk"), "{}", error.content);
        assert!(!error.content.contains("cyber_policy"), "the code stays out of what a model could read: {}", error.content);
        assert!(error.ephemeral, "the error stays visible to people and out of the model's history");

        let history = rehydrated(&kernel, context);
        let model_sees = serde_json::to_string(&history).unwrap();
        assert!(!model_sees.contains("cyber_policy") && !model_sees.contains("flagged"), "{model_sees}");
        assert_eq!(history.last().unwrap().as_text(),
            Some("[The previous request got no reply because the provider declined it. Continue from the last result.]"));

        // The next message continues without ceremony.
        submit_text(&kernel, context, call.principal_id, "next").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let sent = sent.lock().clone();
        assert_eq!(user_text(sent[1].last().unwrap()), Some("next"), "{:#?}", sent[1]);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// While a context's latest turn was refused, a drive or wake is not
    /// admitted: repeating the request would be declined again. A person's
    /// prompt starts a newer turn and lifts the hold.
    #[tokio::test]
    async fn a_refused_context_is_held_against_drives_until_a_person_prompts() {
        let refusal = StreamEvent::Error(crate::llm::StreamError::new(
            crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "declined"));
        let (mock, _sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal], text_reply("carrying on")])
            .recording_sent_messages();
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
        assert!(kernel.kernel_db().lock().last_turn_was_refused(context).unwrap(), "the refused turn is on record");

        let drive = || crate::runtime::turn_request::TurnRequest {
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None, score: None,
        };
        let error = kernel.request_turn(drive()).expect_err("a refused context is not driven");
        assert!(error.contains("declined") && error.contains("prompt"), "{error}");

        submit_text(&kernel, context, call.principal_id, "next").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(!kernel.kernel_db().lock().last_turn_was_refused(context).unwrap(), "a person's prompt lifts the hold");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A refused turn leaves one ask for the context's reviewer, with none of
    /// the provider's words in it; a person's prompt, which lifts the hold on
    /// its own, withdraws the ask.
    #[tokio::test]
    async fn a_refused_turn_asks_its_reviewer_and_a_prompt_withdraws_the_ask() {
        let refusal = StreamEvent::Error(crate::llm::StreamError::new(
            crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "flagged for possible risk"));
        let (mock, _sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal], text_reply("carrying on")])
            .recording_sent_messages();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

        let pending = || {
            let db = kernel.kernel_db().lock();
            let mut rows = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap();
            rows.retain(|row| row.origin == approval_ledger::types::Origin::Refusal);
            rows
        };
        let asks = pending();
        let [ask] = &asks[..] else { panic!("one refusal ask: {asks:?}") };
        assert_eq!(ask.context_id, context.as_bytes().to_vec());
        assert_eq!(ask.reviewer_id.as_deref(), Some(call.principal_id.as_bytes().as_slice()), "the senpai's performer reviews it");
        assert!(ask.description.contains("declined"), "{}", ask.description);
        assert!(!ask.description.contains("cyber_policy") && !ask.description.contains("flagged"), "{}", ask.description);

        submit_text(&kernel, context, call.principal_id, "next").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(pending().is_empty(), "a person's prompt withdraws the ask");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// The ask opens only after the turn's record says `refused`: an answer
    /// lifts the hold on that record, so one that landed first would lift
    /// nothing and leave the context held with its answer spent.
    #[tokio::test]
    async fn the_refusal_ask_opens_after_the_turn_is_recorded_refused() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let refusal = StreamEvent::Error(crate::llm::StreamError::new(
            crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "declined"));
        let (mock, _sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal]]).recording_sent_messages();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let order = Arc::new(parking_lot::Mutex::new(Vec::<&'static str>::new()));
        let seen = order.clone();
        kernel.kernel_db().lock().conn_for_test_mut().authorizer(Some(move |ctx: AuthContext<'_>| {
            match ctx.action {
                AuthAction::Update { table_name: "turns", column_name: "stop_reason" } => seen.lock().push("turn_closed"),
                AuthAction::Insert { table_name: "approvals" } => seen.lock().push("ask_opened"),
                _ => {}
            }
            Authorization::Allow
        })).unwrap();
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
        kernel.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
        assert_eq!(*order.lock(), ["turn_closed", "ask_opened"]);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A refusal repeats for the same request, so the turn that met one stops:
    /// no completion or drift resumes the context on its own until a new
    /// explicit drive or prompt opens a new epoch.
    #[tokio::test]
    async fn a_refusal_closes_the_continuation_to_automatic_resume() {
        let (kernel, context, after, _call) = fixture(None).await;
        let now = kaijutsu_types::now_millis() as i64;
        let epoch = {
            let db = kernel.kernel_db().lock();
            let origin = db.begin_continuation(context, now).unwrap();
            let epoch = db.continuation_epoch(context).unwrap().expect("an open epoch");
            let _ = origin;
            db.record_continuation_request(context, epoch, now).unwrap();
            db.record_continuation_yield(context, epoch, now).unwrap();
            assert!(db.automatic_resume_allowed(context, epoch, now, 30 * 60 * 1000).unwrap(), "a yielded epoch resumes on its own");
            epoch
        };
        let error = kernel.blocks().insert_error_block_as(context, &after,
            &kaijutsu_types::ErrorPayload { category: kaijutsu_types::ErrorCategory::Stream, severity: kaijutsu_types::ErrorSeverity::Error,
                code: None, detail: Some("declined".into()), span: None, source_kind: None }, "stream error: declined", Some(PrincipalId::system())).unwrap();

        settle_refusal(&kernel.blocks().clone(), kernel.kernel_db(), context, &error);

        assert!(!kernel.kernel_db().lock().automatic_resume_allowed(context, epoch, now, 30 * 60 * 1000).unwrap(),
            "a refused context is not resumed on its own");
        let block = kernel.blocks().block_snapshots(context).unwrap().into_iter().find(|b| b.id == error).unwrap();
        assert!(block.ephemeral && !crate::llm::hydrate::is_history_eligible(&block), "the error is out of the model's history");
    }

    #[tokio::test]
    async fn a_note_accepted_by_a_failing_turn_gets_a_turn_of_its_own() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider fell over"))],
            text_reply("ack"),
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        submit_text(&kernel, context, call.principal_id, "a note").await;
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
            .expect("the undelivered note must start the next turn").unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::EndTurn, .. }), "{event:?}");
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(user_text(sent[1].last().unwrap()), Some("a note"), "{:#?}", sent[1]);
        let notice = &sent[1][sent[1].len() - 2];
        assert_eq!(notice.role, crate::llm::Role::System, "the failure notice precedes the note: {:#?}", sent[1]);
        assert!(notice.as_text().unwrap().starts_with("[The previous turn failed before it finished: "), "{notice:?}");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn a_note_sent_after_a_soft_interrupt_gets_a_turn_of_its_own() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
                input: serde_json::json!({}), signature: None }, done("tool_use")],
            text_reply("ack"),
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        assert!(kernel.turns().interrupt(context, false));
        submit_text(&kernel, context, call.principal_id, "a note").await;
        hold.release.notify_one();

        let first = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(matches!(first.payload, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: false }, .. }),
            "{first:?}");
        let second = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
            .expect("a stopping turn refuses the note, which starts its own turn").unwrap();
        assert!(matches!(second.payload, TurnFlow::Completed { reason: TurnStopReason::EndTurn, .. }), "{second:?}");
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(user_text(sent[1].last().unwrap()), Some("a note"), "{:#?}", sent[1]);
        let notice = &sent[1][sent[1].len() - 2];
        assert_eq!(notice.role, crate::llm::Role::System, "the interrupt notice precedes the note: {:#?}", sent[1]);
        assert!(notice.as_text().unwrap().starts_with("[The previous turn was interrupted"), "{notice:?}");
        kernel.shutdown_runtime_worker().await.unwrap();
    }


    #[tokio::test]
    async fn a_note_whose_inference_fails_gets_a_turn_of_its_own() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
                input: serde_json::json!({}), signature: None }, done("tool_use")],
            vec![StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider fell over"))],
            text_reply("ack"),
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        submit_text(&kernel, context, call.principal_id, "a note").await;
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
            .expect("the request that carried the note failed, so the note starts the next turn").unwrap();
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 3);
        assert_eq!(user_text(sent[1].last().unwrap()), Some("a note"), "{:#?}", sent[1]);
        assert!(sent[2].iter().any(|m| user_text(m) == Some("a note")), "{:#?}", sent[2]);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn a_timed_turn_leaves_a_note_for_the_next_turn() {
        use super::super::turn_request::{TurnAdmission, TurnRequest};
        use kaijutsu_hyoushigi::{Fallback, TickClock};
        use kaijutsu_types::{Tick, TrackId};
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
                input: serde_json::json!({}), signature: None }, done("tool_use")],
            text_reply("X:1\nK:C\nCDEF|\n"),
            text_reply("ack"),
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let track = TrackId::new("timed-note").unwrap();
        let _timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let TurnAdmission::Accepted { .. } = kernel.request_turn(TurnRequest {
            context_id: context, after_block_id: after, content: String::new(),
            principal_id: call.principal_id, continuation_epoch: None,
            score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
        }).unwrap() else { panic!("score admission must be accepted") };
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        submit_text(&kernel, context, call.principal_id, "a note").await;
        hold.release.notify_one();

        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
                .expect("the timed turn and then the note's turn").unwrap();
        }
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 3);
        assert!(!sent[1].iter().any(|m| user_text(m) == Some("a note")),
            "a turn a beat waits on takes no input: {:#?}", sent[1]);
        assert_eq!(user_text(sent[2].last().unwrap()), Some("a note"), "{:#?}", sent[2]);
        kernel.shutdown_runtime_worker().await.unwrap();
    }


    /// Land a drift block at the log tail and offer it to the running turn,
    /// as `kj drift push` does after its rc lifecycle.
    fn drift_in(kernel: &Kernel, context: ContextId, text: &str) -> BlockId {
        let tail = kernel.blocks().last_block_id(context);
        let block = kernel.blocks().insert_drift_block_as(context, None, tail.as_ref(), text, ContextId::new(),
            None, kaijutsu_types::DriftKind::Push, Some(PrincipalId::new())).unwrap();
        assert!(kernel.turns().offer_input(context, crate::runtime::turn_state::LiveInput {
            block, wake: crate::runtime::turn_state::Wake::Drift }));
        block
    }

    fn mentions(request: &[LlmMessage], text: &str) -> bool {
        request.iter().any(|m| serde_json::to_string(m).unwrap().contains(text))
    }

    #[tokio::test]
    async fn a_drift_during_a_tool_round_joins_the_next_request() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
                input: serde_json::json!({}), signature: None }, done("tool_use")],
            text_reply("ack"),
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        drift_in(&kernel, context, "a sibling's finding");
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err());
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        assert!(mentions(&sent[1], "a sibling's finding"), "{:#?}", sent[1]);
        assert_eq!(sent[1].last().unwrap().role, crate::llm::Role::User, "without the tool, a drift is a wrapped user message");
        let mut expected = sent[1].clone();
        expected.push(LlmMessage::assistant("ack"));
        assert_same_wire(&rehydrated(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A tool that attaches an image (`view_image`, an MCP screenshot) puts it
    /// in the request that follows its round, behind the round's result, and
    /// the log keeps that order for the next hydration.
    #[tokio::test]
    async fn an_image_a_tool_attaches_joins_the_next_request() {
        use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
            KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
        const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R'];
        use crate::mcp::servers::ImageStore;
        struct Snap { id: InstanceId, images: ImageStore }
        #[async_trait::async_trait]
        impl McpServerLike for Snap {
            fn instance_id(&self) -> &InstanceId { &self.id }
            async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
                Ok(vec![KernelTool { instance: self.id.clone(), name: "snap".into(), description: None,
                    input_schema: serde_json::json!({"type": "object"}) }])
            }
            async fn call_tool(&self, _: KernelCallParams, ctx: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
                let hash = self.images.attach(ctx.context_id, ctx.actor_id, "image/png", PNG).expect("attach");
                Ok(KernelToolResult::text(format!("attached {hash}")))
            }
            fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
                tokio::sync::broadcast::channel(1).1
            }
        }
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "call_1".into(), name: "snap".into(), input: serde_json::json!({}), signature: None },
                done("tool_use")],
            text_reply("I see a pixel"),
        ]).recording_sent_messages();
        let (kernel, context, _after, call) = fixture_with_slots(
            Some(mock),
            &[("model", "mock", "mock-model"), ("image", "mock", "mock-model")],
        )
        .await;
        let instance = InstanceId::new("snap-test");
        kernel.broker().register(Arc::new(Snap { id: instance.clone(), images: kernel.image_store() }),
            InstancePolicy::default()).await.unwrap();
        kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "look").await;

        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let hash = kaijutsu_cas::ContentHash::from_data(PNG).to_string();
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        let image_at = sent[1].iter().position(|m| serde_json::to_string(m).unwrap().contains("\"Media\""));
        let result_at = sent[1].iter().position(|m| mentions(std::slice::from_ref(m), &format!("attached {hash}")));
        assert!(image_at.is_some() && result_at < image_at,
            "the image follows the round's result in the next request: {:#?}", sent[1]);
        // A request carries the image's bytes; a replay of the log carries
        // its hash until the request resolves it.
        let mut expected = sent[1].clone();
        for message in &mut expected {
            if let crate::llm::MessageContent::Blocks(blocks) = &mut message.content {
                for block in blocks {
                    if let crate::llm::ContentBlock::Media { media_type, data_base64, .. } = block {
                        assert!(data_base64.take().is_some(), "the request carried the bytes");
                        assert_eq!(media_type, "image/png", "the request carried the CAS-recorded type");
                        *media_type = kaijutsu_types::ContentType::Media.as_mime().to_string();
                    }
                }
            }
        }
        expected.push(LlmMessage::assistant("I see a pixel"));
        assert_same_wire(&rehydrated(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Without an explicit `image` slot, a turn sends a text marker instead of
    /// resolving or sending raw image bytes — even when the provider supports images.
    #[tokio::test]
    async fn media_without_slot_sends_marker_instead_of_bytes() {
        const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R'];
        let (mock, sent) = MockClient::new("")
            .with_scripted_stream(vec![text_reply("no image slot")])
            .recording_sent_messages();
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let hash = kernel.image_store().attach(context, call.principal_id, "image/png", PNG).unwrap();
        let _ = after;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "describe").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 1);
        let wire = serde_json::to_string(&sent[0]).unwrap();
        assert!(!wire.contains("\"Media\""), "bytes/Media block must not be sent without image slot: {wire}");
        assert!(wire.contains("no `image` slot"), "marker must name missing slot: {wire}");
        assert!(wire.contains(&hash.to_string()));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// When a context's `image` slot names a different model than its `model` slot
    /// and `rendition_index` holds a cached description by that maker, the turn
    /// substitutes the description text in place of raw media bytes.
    #[tokio::test]
    async fn media_with_different_slot_substitutes_cached_rendition_description() {
        const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R'];
        let (mock, sent) = MockClient::new("")
            .with_scripted_stream(vec![text_reply("got description")])
            .recording_sent_messages();
        let (kernel, context, _after, call) = fixture_with_slots(
            Some(mock),
            &[("model", "mock", "mock-model"), ("image", "vision", "vision-pro")],
        )
        .await;
        let hash = kernel.image_store().attach(context, call.principal_id, "image/png", PNG).unwrap();
        {
            let db = kernel.kernel_db().lock();
            let actor = db.context_character(context).unwrap().unwrap().principal_id;

            let shadow = ContextId::new();
            let ws = db.get_or_create_default_workspace(actor).unwrap();
            db.insert_context_with_document(&crate::ContextRow {
                context_id: shadow, label: Some("desc-shadow".into()), system_prompt: None,
                context_state: ContextState::Live, created_at: 0, created_by: actor,
                forked_from: Some(context), fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: Some(actor), senpai_ctx: Some(context), persona: None, board_id: None,
            }, ws).unwrap();
            db.mark_shadow(shadow, crate::kernel_db::DESCRIBE_SHADOW).unwrap();
            drop(db);
            kernel.blocks().create_document(shadow, DocumentKind::Conversation, None).unwrap();
            let source_block = kernel.blocks().non_draft_snapshots(context).unwrap()
                .into_iter().find(|b| b.content_type == ContentType::Media).unwrap().id;
            let key = crate::kernel_db::IndexKey::new(
                &hash.to_string(),
                crate::kernel_db::DESCRIBE_SHADOW,
                "vision/vision-pro",
            );
            kernel.blocks().append_block_recorded(
                shadow,
                crate::block_store::RecordedBlockInsert {
                    role: Role::Model,
                    kind: BlockKind::Text,
                    content: "a neon synthwave sun over a grid".into(),
                    status: Status::Done,
                    content_type: ContentType::Plain,
                    author: actor,
                    ansi: None,
                    shell: None,
                },
                |db, rendition_id| {
                    db.record_rendition(
                        &crate::kernel_db::Rendition { block: *rendition_id, source: source_block, span: None },
                        Some(&key),
                    )
                },
            ).unwrap();
        }
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "look").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 1);
        let wire = serde_json::to_string(&sent[0]).unwrap();
        assert!(!wire.contains("\"Media\""), "raw bytes must not be sent when routed to another slot: {wire}");
        assert!(wire.contains("a neon synthwave sun over a grid"), "description missing: {wire}");
        assert!(wire.contains("vision/vision-pro"), "maker missing: {wire}");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A drift into an idle context starts no turn, so one that lands during
    /// the final inference does not extend the turn either; the next turn
    /// reads it.
    #[tokio::test]
    async fn a_drift_during_the_final_inference_does_not_extend_the_turn() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![text_reply("done")])
            .recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        drift_in(&kernel, context, "a sibling's finding");
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
            "an undelivered drift starts no turn");
        assert_eq!(sent.lock().len(), 1);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A completion notice whose notice allows an automatic resume earns the
    /// turn another inference, as it would have woken an idle context.
    #[tokio::test]
    async fn a_resumable_completion_during_the_final_inference_continues_the_turn() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![text_reply("waiting on it"), text_reply("ack")])
            .recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        complete_in(&kernel, context, "Shell operation op-1 completed", true);
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
            "a completion the turn delivered owes no continuation of its own");
        assert!(!kernel.blocks().block_snapshots(context).unwrap().iter().any(|b| b.kind == BlockKind::Error),
            "the delivered notice never reaches its post-turn wake");
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        // A context without `get_system_messages` reads it as system text.
        let last = sent[1].last().unwrap();
        assert_eq!((last.role, last.as_text()), (crate::llm::Role::System, Some("Shell operation op-1 completed")));
        let mut expected = sent[1].clone();
        expected.push(LlmMessage::assistant("ack"));
        assert_same_wire(&rehydrated(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Land a completion notice at the log tail, as `insert_completion_notice`
    /// writes it, and offer it to the running turn.
    fn complete_in(kernel: &Kernel, context: ContextId, text: &str, resume_allowed: bool) -> BlockId {
        let tail = kernel.blocks().last_block_id(context);
        let notice = kernel.blocks().insert_block_as(context, None, tail.as_ref(), Role::System, BlockKind::Notification,
            text, Status::Done, ContentType::Plain, Some(PrincipalId::system())).unwrap();
        assert!(kernel.turns().offer_input(context, crate::runtime::turn_state::LiveInput { block: notice,
            wake: crate::runtime::turn_state::Wake::Completion {
                source: crate::runtime::completion_notice::Source::Shell("op-1".into()), resume_allowed } }));
        notice
    }

    /// Offer the context `builtin.turn`, so its turns declare `done` and
    /// `get_system_messages`.
    async fn offer_system_messages(kernel: &Arc<Kernel>, context: ContextId) {
        kernel.broker().register(Arc::new(crate::mcp::servers::BuiltinTurnServer::new()),
            crate::mcp::InstancePolicy::for_kernel(kernel)).await.unwrap();
        kernel.broker().set_binding(context, crate::mcp::ContextToolBinding::with_instances(vec![
            crate::mcp::InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE)])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(kernel, context).await;
    }

    /// What a fresh hydration of the whole log sends to a context offered
    /// `get_system_messages`.
    fn rehydrated_with_system_messages(kernel: &Kernel, context: ContextId) -> Vec<LlmMessage> {
        let mut mailbox = crate::ConversationMailbox::new();
        mailbox.set_instruction_form(InstructionForm::SystemMessagesTool);
        mailbox.catch_up(&kernel.blocks().block_snapshots(context).unwrap());
        mailbox.snapshot()
    }

    /// The call id and entries of an emulated `get_system_messages` call
    /// and its result: `call` must end with the call, `result` answer it.
    fn system_messages(call: &LlmMessage, result: &LlmMessage) -> (String, Vec<serde_json::Value>) {
        let crate::llm::MessageContent::Blocks(calls) = &call.content else { panic!("no call: {call:?}") };
        let Some(ContentBlock::ToolUse { id, name, input, .. }) = calls.last() else { panic!("no call: {call:?}") };
        assert_eq!((call.role, name.as_str(), input), (crate::llm::Role::Assistant, SYSTEM_MESSAGES_TOOL, &serde_json::json!({})));
        let crate::llm::MessageContent::Blocks(results) = &result.content else { panic!("no result: {result:?}") };
        let [ContentBlock::ToolResult { tool_use_id, content, is_error: false }] = &results[..] else { panic!("{result:?}") };
        assert_eq!(tool_use_id, id);
        assert!(!content.contains(": "), "compact JSON: {content}");
        let body: serde_json::Value = serde_json::from_str(content).unwrap();
        (id.clone(), body["messages"].as_array().unwrap().clone())
    }

    /// In a context offered `get_system_messages`, a completion and a drift
    /// that arrive during a tool round are one call after its results, with
    /// one entry each in log order, and a later hydration sends the same.
    #[tokio::test]
    async fn a_completion_and_a_drift_during_a_tool_round_are_one_get_system_messages_call() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
                input: serde_json::json!({}), signature: None }, done("tool_use")],
            text_reply("ack"),
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        offer_system_messages(&kernel, context).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        let notice = complete_in(&kernel, context, "Shell operation op-1 completed", false);
        drift_in(&kernel, context, "a sibling's finding");
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        let n = sent[1].len();
        assert!(matches!(&sent[1][n - 3].content, crate::llm::MessageContent::Blocks(b)
            if matches!(&b[..], [ContentBlock::ToolResult { tool_use_id, .. }] if tool_use_id == "call_1")), "{:#?}", sent[1]);
        let (id, entries) = system_messages(&sent[1][n - 2], &sent[1][n - 1]);
        assert_eq!(id, format!("kj_system_{}_{}", notice.principal_id.short(), notice.seq), "named for its first block");
        assert_eq!(entries[0], serde_json::json!({"from": "kaijutsu", "text": "Shell operation op-1 completed"}));
        assert_eq!(entries[1]["kind"], "push");
        assert_eq!(entries[1]["text"], "a sibling's finding");
        assert!(entries[1]["from"].as_str().unwrap().starts_with("context "), "{entries:?}");
        assert_eq!(entries.len(), 2);
        let mut expected = sent[1].clone();
        expected.push(LlmMessage::assistant("ack"));
        assert_same_wire(&rehydrated_with_system_messages(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A completion that arrives during the final inference is a call joined
    /// to the replayed reply, as hydration joins it.
    #[tokio::test]
    async fn a_completion_during_the_final_inference_joins_the_reply_as_a_get_system_messages_call() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![text_reply("waiting on it"), text_reply("ack")])
            .recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        offer_system_messages(&kernel, context).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        complete_in(&kernel, context, "Shell operation op-1 completed", true);
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        let n = sent[1].len();
        let (_, entries) = system_messages(&sent[1][n - 2], &sent[1][n - 1]);
        assert_eq!(entries, [serde_json::json!({"from": "kaijutsu", "text": "Shell operation op-1 completed"})]);
        assert!(matches!(&sent[1][n - 2].content, crate::llm::MessageContent::Blocks(b)
            if matches!(&b[0], ContentBlock::Text { text } if text == "waiting on it")), "{:#?}", sent[1]);
        let mut expected = sent[1].clone();
        expected.push(LlmMessage::assistant("ack"));
        assert_same_wire(&rehydrated_with_system_messages(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// The nudge after a text-only reply and a completion pending at that
    /// point are one call, in log order. A person's note that arrived after
    /// the completion stays after the call.
    #[tokio::test]
    async fn a_nudge_and_a_completion_at_the_same_point_are_one_get_system_messages_call() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            text_reply("Next I'll run the tests."),
            vec![StreamEvent::ToolUse { id: "call_done".into(), name: "done".into(),
                input: serde_json::json!({"status": "done", "feedback": "ran them"}), signature: None }, done("tool_use")],
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        offer_system_messages(&kernel, context).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.principal_id, TurnOrigin::Autonomous, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        complete_in(&kernel, context, "Shell operation op-1 completed", false);
        submit_text(&kernel, context, call.principal_id, "a note").await;
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2, "one more inference: {sent:#?}");
        let n = sent[1].len();
        assert_eq!(user_text(&sent[1][n - 1]), Some("a note"), "{:#?}", sent[1]);
        let (_, entries) = system_messages(&sent[1][n - 3], &sent[1][n - 2]);
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0]["text"], "Shell operation op-1 completed");
        assert!(entries[1]["text"].as_str().unwrap().starts_with("You replied without a tool call"), "{entries:?}");
        assert_eq!(sent[1].iter().filter(|m| serde_json::to_string(m).unwrap().contains(SYSTEM_MESSAGES_TOOL)).count(), 1,
            "one call: {:#?}", sent[1]);
        assert_same_wire(&rehydrated_with_system_messages(&kernel, context)[..n], &sent[1]);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn a_draft_started_before_a_turn_runs_submits_at_the_tail_and_hydrates_in_order() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            text_reply("first reply"),
            text_reply("second reply"),
        ]).recording_sent_messages();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let dispatcher = Arc::new(crate::KjDispatcher::new(
            kernel.drift().clone(),
            kernel.blocks().clone(),
            kernel.kernel_db().clone(),
            kernel.clone(),
        ));
        dispatcher.set_self_arc();
        kernel.broker().set_kj_dispatcher(&dispatcher).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");

        // Player starts composing a draft before the first turn's blocks land.
        kernel.blocks().edit_draft(context, call.principal_id, 0, "follow-up from draft", 0).unwrap();

        // First turn runs and writes its user + assistant blocks while the draft is still unsent.
        submit_text(&kernel, context, call.principal_id, "first prompt").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

        // Player presses Enter to submit the draft.
        crate::runtime::prompt::submit(
            &kernel,
            context,
            call.principal_id,
            SessionId::new(),
            crate::runtime::prompt::PromptSource::Draft { edge: None },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            user_text(sent[1].last().unwrap()),
            Some("follow-up from draft"),
            "the promoted draft must be the final user message on the second turn, not buried before the first turn's reply: {:#?}",
            sent[1]
        );
        let mut expected = sent[1].clone();
        expected.push(LlmMessage::assistant("second reply"));
        assert_same_wire(&rehydrated(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn a_turn_anchored_before_a_later_hydrated_block_places_its_reply_after_that_block() {
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            text_reply("answered both"),
        ]).recording_sent_messages();
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");

        // A second user block lands after `after` before the turn hydrates `context`.
        let later_user = kernel.blocks().insert_block_as(
            context,
            None,
            Some(&after),
            Role::User,
            BlockKind::Text,
            "second user prompt",
            Status::Done,
            ContentType::Plain,
            Some(call.principal_id),
        ).unwrap();

        // Start the turn anchored at `after` (preceding `later_user`).
        start_fixture_turn(
            &kernel,
            kernel.admit_context(context).unwrap(),
            &after,
            call.clone(),
            call.principal_id,
            TurnOrigin::Interactive,
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 1);
        assert!(
            mentions(&sent[0], "second user prompt"),
            "hydration folded the later user block into the turn's request"
        );

        let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
        assert_eq!(
            blocks.last().map(|b| (b.role, b.content.as_str())),
            Some((Role::Model, "answered both")),
            "the model reply must land after every block the turn hydrated, never leaving the hydrated user block at the tail: {blocks:#?}"
        );
        let pos = |id: &BlockId| blocks.iter().position(|b| &b.id == id).unwrap();
        let reply_id = blocks.iter().find(|b| b.role == Role::Model).unwrap().id;
        assert!(pos(&after) < pos(&later_user) && pos(&later_user) < pos(&reply_id));

        let mut expected = sent[0].clone();
        expected.push(LlmMessage::assistant("answered both"));
        assert_same_wire(&rehydrated(&kernel, context), &expected);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn tool_use_signature_persists_and_rehydrates() {
        let done = |reason: &str| StreamEvent::Done {
            stop_reason: Some(reason.into()),
            input_tokens: Some(1),
            output_tokens: Some(1),
            extra: None,
        };
        let (mock, sent) = MockClient::new("")
            .with_scripted_stream(vec![
                vec![
                    StreamEvent::ToolUse {
                        id: "call_sig".into(),
                        name: "nonexistent_tool".into(),
                        input: serde_json::json!({"x": 1}),
                        signature: Some("gemini:sig-1".into()),
                    },
                    done("tool_use"),
                ],
                vec![
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("after tool".into()),
                    StreamEvent::TextEnd,
                    done("end_turn"),
                ],
            ])
            .recording_sent_messages();
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");

        start_fixture_turn(
            &kernel,
            kernel.admit_context(context).unwrap(),
            &after,
            call.clone(),
            call.principal_id,
            TurnOrigin::Interactive,
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), completed.recv())
            .await
            .unwrap()
            .unwrap();

        let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
        let tool_block = blocks
            .iter()
            .find(|b| b.kind == BlockKind::ToolCall && b.tool_use_id.as_deref() == Some("call_sig"))
            .expect("tool call block persisted");
        assert_eq!(tool_block.signature.as_deref(), Some("gemini:sig-1"));

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        let round2_sig = sent[1]
            .iter()
            .flat_map(|m| match &m.content {
                crate::llm::MessageContent::Blocks(blocks) => blocks.as_slice(),
                crate::llm::MessageContent::Text(_) => &[],
            })
            .find_map(|b| match b {
                ContentBlock::ToolUse { id, signature, .. } if id == "call_sig" => {
                    Some(signature.clone())
                }
                _ => None,
            });
        assert_eq!(round2_sig, Some(Some("gemini:sig-1".to_string())));

        let rehydrated_msgs = rehydrated(&kernel, context);
        let rehydrated_sig = rehydrated_msgs
            .iter()
            .flat_map(|m| match &m.content {
                crate::llm::MessageContent::Blocks(blocks) => blocks.as_slice(),
                crate::llm::MessageContent::Text(_) => &[],
            })
            .find_map(|b| match b {
                ContentBlock::ToolUse { id, signature, .. } if id == "call_sig" => {
                    Some(signature.clone())
                }
                _ => None,
            });
        assert_eq!(rehydrated_sig, Some(Some("gemini:sig-1".to_string())));

        kernel.shutdown_runtime_worker().await.unwrap();
    }

}
