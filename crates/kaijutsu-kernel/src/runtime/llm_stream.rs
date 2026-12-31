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
use crate::mcp::servers::shell::KernelShell;
use crate::{Kernel, LlmMessage, Provider, SharedBlockStore};
use kaijutsu_types::ToolKind as TypesToolKind;
use kaijutsu_types::{ContextId, PrincipalId};

use crate::runtime::interrupt::ContextInterruptState;
use super::turn_state::{ConversationCache, Disposition, TurnLease};
use crate::kj::yield_intent::YieldIntent;

mod actor_reminders;
mod instructions;
mod lifetime;
mod write_point;

use instructions::{instruct, rotation_signoff_notice};
use lifetime::{finish_turn_record, record_turn_end, settle_refusal, settle_rotation};
use write_point::{advance_past_non_history_blocks, advance_write_point};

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
        "conversation is an estimated ~{estimate} tokens against this context's {window}-token \
         limit on {model_name} (~{pct:.0}%). The turn was sent anyway; the provider is the hard limit. \
         Remedies: exclude large blocks then fork; `kj fork --compact`; if the limit is \
         wrong, raise the character's `--context-cap` (`kj character model set`) or the model's window \
         (`kj backend model set '{provider_name}' '{model_name}' --context-window '<N>'`), then \
         rotate the context to bind it."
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
    FinalInference(Option<i64>),
    /// With a kernel instruction the turn just recorded, which always
    /// triggers it.
    Instruction,
}

enum Delivered {
    Nothing,
    Independent,
    Completion(super::completion_notice::LiveCompletion),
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
) -> Result<Delivered, StreamFailure> {
    use super::completion_notice::LiveCompletion;
    use super::turn_state::Wake;
    let pending = kernel.turns().pending_inputs(context_id, turn_id);
    let wanted = match point {
        Delivery::ToolRound => !pending.is_empty(),
        Delivery::FinalInference(_) => pending.iter().any(|input| input.wake.continues_turn()),
        Delivery::Instruction => true,
    };
    if !wanted { return Ok(Delivered::Nothing) }
    let blocks = documents.block_snapshots(context_id)
        .map_err(|error| StreamFailure::LiveInput(error.to_string()))?;
    let tail = mailbox.live_tail(&blocks, write_point).map_err(StreamFailure::LiveInput)?;
    // Only a wake carried in this request can authorize it. A later submit
    // stays pending for the next delivery or the turn's normal follow-up.
    let mut reason = Delivered::Independent;
    if let Delivery::FinalInference(epoch) = point {
        let mut sources = Vec::new();
        let mut independent = false;
        for input in pending.iter().filter(|input| tail.delivered.contains(&input.block)) {
            match &input.wake {
                Wake::Submit { .. } | Wake::Ping { .. } => { independent = true; break; }
                Wake::Completion { source, resume_allowed: true } => sources.push((input.block, source.clone())),
                _ => {}
            }
        }
        if !independent {
            let Some(epoch) = epoch else { return Ok(Delivered::Nothing) };
            if sources.is_empty() { return Ok(Delivered::Nothing); }
            let wake = LiveCompletion { epoch, sources };
            let Some(window) = LiveCompletion::window_ms(kernel, context_id).await else { return Ok(Delivered::Nothing) };
            if !matches!(wake.allowed(&kernel_db.lock(), context_id, kaijutsu_types::now_millis() as i64, window), Ok(true)) {
                return Ok(Delivered::Nothing);
            }
            reason = Delivered::Completion(wake);
        }
    }
    // Input the turn cannot reach stays pending, and the turn's end handles
    // it by its wake.
    carried.extend(tail.delivered.iter().copied());
    carried.extend(pending.iter().map(|input| input.block).filter(|block| mailbox.has_seen(block)));
    let Some(last) = tail.delivered.last().copied() else { return Ok(Delivered::Nothing) };
    *write_point = last;
    let mut delivered = tail.messages;
    if delivered.is_empty() {
        return Ok(Delivered::Nothing);
    }
    crate::llm::resolve_turn_media(
        &mut delivered,
        kernel.cas().clone(),
        Some(media_cache),
        kernel_db,
        documents,
        media_slots,
        context_id,
    )
    .await;
    tracing::info!(%context_id, blocks = tail.delivered.len(), messages = delivered.len(),
        "Delivered input to the running turn");
    crate::llm::hydrate::append_delivered(messages, delivered);
    Ok(reason)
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
        if let Wake::Completion { source, resume_allowed: true } = &input.wake
            && let Err(error) = super::completion_notice::resume_after_turn(kernel, source, input.block).await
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

/// Append the change of effort this turn needs, if any, after its input. A
/// block of its own leaves everything the provider has read as it was.
fn change_effort(
    documents: &SharedBlockStore,
    context_id: ContextId,
    opening: &kaijutsu_types::BlockId,
    base: &str,
    model: &str,
    policy: Option<(kaijutsu_types::BlockId, u32)>,
) -> crate::BlockStoreResult<()> {
    let blocks = documents.block_snapshots(context_id)?;
    // The new block takes one place in the window.
    let kept = policy.map(|(marker, window)| {
        crate::llm::mailbox::hydration_keep_set(&blocks, Some(marker), (window as usize).saturating_sub(1))
    });
    let sent = |at: usize| kept.as_ref().is_none_or(|runs| runs.iter().any(|run| run.contains(&at)));
    let now = kaijutsu_types::now_millis() as i64;
    let Some(effort) = crate::llm::effort::change_for_turn(&blocks, sent, opening, base, model, now) else {
        return Ok(());
    };
    // Before an unsent draft, where the turn's own output goes.
    let mut after = *opening;
    advance_write_point(&blocks, &mut after, |b| b.status == Status::Draft || b.is_held_drift());
    let change = documents.insert_block_as(
        context_id, None, Some(&after), Role::System, BlockKind::Notification,
        format!("Reasoning effort is now {effort}."), Status::Done, ContentType::Plain, Some(PrincipalId::system()),
    )?;
    documents.set_provider_payload(context_id, &change, Some(crate::llm::effort::change_payload(&effort)))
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

/// Count `ToolLoaded` notification blocks in `context_id`.
fn tool_loaded_count(documents: &SharedBlockStore, context_id: ContextId) -> usize {
    documents.block_snapshots(context_id).map_or(0, |blocks| {
        blocks.iter().filter(|b| {
            b.notification.as_ref().is_some_and(|n| n.kind == kaijutsu_types::NotificationKind::ToolLoaded)
        }).count()
    })
}

/// Reporting depends on effective authority, not whether `done` was loaded
/// into this request, nor on the special surface of a rotation signoff.
pub(crate) async fn can_report_yield(kernel: &Kernel, context_id: ContextId, principal_id: PrincipalId) -> bool {
    kernel.list_bound_tools(context_id, principal_id).await.is_ok_and(|bound| {
        bound.iter().any(|(_, tool)| tool.instance.as_str() == crate::mcp::servers::BuiltinTurnServer::INSTANCE
            && tool.name == DONE_TOOL)
    })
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
    tool_ctx: &crate::mcp::CallContext,
) -> Option<SignoffSurface> {
    use crate::mcp::{CallContext, InstanceId};
    let server = kernel
        .broker()
        .instances_snapshot()
        .await
        .into_iter()
        .find(|(instance, _)| *instance == InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE))
        .map(|(_, server)| server)?;
    let ctx = CallContext::of(
        crate::invocation::Invocation { context_id: Some(context_id), ..tool_ctx.inv.clone() },
        tool_ctx.kernel_id,
    );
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

/// A turn admitted and not yet prepared.
pub(super) struct AdmittedTurn<'a> {
    pub context_id: ContextId,
    pub after_block_id: kaijutsu_types::BlockId,
    pub tool_ctx: crate::mcp::CallContext,
    pub user_principal_id: PrincipalId,
    pub origin: TurnOrigin,
    pub continuation_epoch: Option<i64>,
    pub turn_lease: TurnLease,
    pub context_admission: super::admission::ContextAdmission,
    pub human: Option<&'a super::console_assist::HumanAdmission>,
}

/// A prepared turn ready to stream on the caller's already-admitted runtime slot.
pub(super) struct PreparedTurn {
    pub(super) params: TurnParams,
    pub(super) turn_lease: TurnLease,
}

/// Prepare an admitted turn and transfer its existing lease to a [`PreparedTurn`]
/// that the caller streams on the same admitted runtime slot.
/// Startup ownership and cancellation belong to `turn_request::queue_startup`.
pub(super) async fn prepare_admitted_turn(
    kernel: &Arc<Kernel>,
    turn: AdmittedTurn<'_>,
) -> Result<PreparedTurn, String> {
    let AdmittedTurn {
        context_id, after_block_id, tool_ctx, user_principal_id, origin, continuation_epoch,
        turn_lease, context_admission, human,
    } = turn;
    debug_assert_eq!(context_admission.context(), context_id);
    let documents = kernel.blocks().clone();
    let kernel_arc = kernel.clone();
    let kernel_db = kernel.kernel_db().clone();
    let conversation_cache = kernel.turns().conversations().clone();

    // A startup error is returned, not recorded here: `queue_startup`
    // records every startup failure once (`turn_request::report_failure`).
    let (identity, review) = super::turn_identity::resolve_for_context(&kernel_arc, context_id, human).await?;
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
        if let Err(error) = documents
            .insert_block_as(
                context_id,
                None,
                Some(&after_block_id),
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Text,
                format!(
                    "The kernel is quiesced, so no turn starts.{reason} Writes still \
                     land — anything you or anyone else writes is saved and will be \
                     here when turns resume. `kj system status` shows the hold. \
                     The owner can check `kj system resume --help` to release it."
                ),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .and_then(|bid| documents.set_ephemeral(context_id, &bid, true))
        {
            tracing::error!(%context_id, %error, "the quiesce explanation was not written");
        }
        return Err(
            "the kernel is quiesced. No turn starts. Check `kj system status` for the hold.".into());
    }

    // Label and state for the situational system-prompt addendum.
    let (ctx_label, ctx_state) = {
        let drift = kernel_arc.drift().read();
        // Guard: block LLM invocation while context is in Staging state
        if let Some(h) = drift.get(context_id)
            && h.state == kaijutsu_types::ContextState::Staging
        {
            // Insert an ephemeral system block explaining why the prompt was rejected
            if let Err(error) = documents
                .insert_block_as(
                    context_id,
                    None,
                    Some(&after_block_id),
                    kaijutsu_types::Role::System,
                    kaijutsu_types::BlockKind::Text,
                    "Context is in staging mode. Use `kj stage commit` to go live.",
                    kaijutsu_types::Status::Done,
                    kaijutsu_types::ContentType::Plain,
                    Some(PrincipalId::system()),
                )
                .and_then(|bid| documents.set_ephemeral(context_id, &bid, true))
            {
                tracing::error!(%context_id, %error, "the staging explanation was not written");
            }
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
                     see `kj backend list` / `kj backend show '{backend_name}'`)"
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
    let supervisor = match crate::llm::system_prompt::supervisor_fact(&kernel_db.lock(), context_id) {
        Ok(fact) => fact,
        Err(e) => {
            tracing::error!("supervisor fact read failed for context {context_id}: {e}");
            return Err(format!("Could not read this context's performer: {e}. The turn was stopped."));
        }
    };
    let loadable_tools = kernel_arc.loadable_tools(context_id).await.map_err(|e| {
        tracing::error!("loadable tools read failed for context {context_id}: {e}");
        format!("Could not read this context's binding: {e}. The turn was stopped.")
    })?;
    let project = crate::llm::system_prompt::project_fact(
        &kernel_db.lock(), kernel_arc.execution(), context_id, Some(context_id), performer.principal_id,
    ).map_err(|e| format!("Could not read this context's project: {e}. The turn was stopped."))?;
    let situational = crate::SituationalContext {
        project,
        context_id: Some(context_id),
        context_label: ctx_label,
        context_state: ctx_state,
        provider: Some(backend_name.clone()),
        model: Some(model_name.clone()),
        performer: Some(performer.clone()),
        supervisor,
        loadable_tools,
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


    // Selection wakes claimed their epoch together with the durable budget.
    let selection_start = continuation_epoch.is_some()
        && super::selection_wake::is_selection_turn(&kernel_db.lock(), turn_lease.id()).map_err(|e| e.to_string())?;
    let continuation_epoch = match continuation_epoch {
        Some(epoch) => {
            let window = kernel_arc.gate_resume_window().await?;
            let window_ms = i64::try_from(window.as_millis())
                .map_err(|error| error.to_string())?;
            if kernel_arc.turns().rotation_settling(context_id) {
                return Err("automatic continuation refused during rotation settlement".into());
            }
            let db = kernel_db.lock();
            if !selection_start && !db.claim_automatic_resume(context_id, epoch, kaijutsu_types::now_millis() as i64, window_ms)
                    .map_err(|error| error.to_string())?
            {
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

    // A console assist turn runs on one inference per step and nothing more
    // (`process_llm_stream`); the admission proves which turn that is.
    let assist = human.is_some();
    Ok(PreparedTurn {
        params: TurnParams {
            provider, documents, context_id, model_name, kernel: kernel_arc, kernel_db,
            tools, after_block_id, system_prompt, max_output_tokens, context_window,
            stream_timeouts, tunables, conversation_cache, user_principal_id,
            provenance: Some(TurnProvenance { performer, reviewer, review_source: review.source }),
            tool_ctx, interrupt, origin, continuation_epoch, assist, selection_start,
        },
        turn_lease,
    })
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
        // An unreadable reply reads the same way on every attempt.
        LlmError::Protocol(_) => RetryDisposition::Permanent,
        // The same history fills the same window on every attempt.
        LlmError::ContextFull(_) => RetryDisposition::Permanent,
        // The balance does not refill during the backoff.
        LlmError::InsufficientBalance(_) => RetryDisposition::Permanent,
    }
}

/// Whether a mid-stream error may be answered by sending the same step again.
/// A transport that ended before the response did (the error's `transport_eof`
/// flag, which each client sets only when its source closes) is a connection
/// closing, not the model stopping: with no block written this attempt,
/// sending the step again repeats no effect. A
/// provider reason whose text is `no_response_completed` does not carry the
/// flag and stays permanent, as does every other `Truncated` reason.
fn mid_stream_cut_is_resendable(error: &StreamError) -> bool {
    error.transport_eof || error.kind.retry_disposition() == RetryDisposition::Transient
}

/// Resolve when `deadline` passes, or never when the step has none yet.
async fn step_deadline_elapsed(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The error a step reports when its wall-clock budget runs out while the
/// provider stream is still starting, shaped like the stream loop's timeout.
fn step_timeout_error(request_timeout: std::time::Duration) -> LlmError {
    LlmError::from(StreamError::new(
        StreamErrorKind::Timeout,
        format!("LLM request timed out after {:?}", request_timeout),
    ))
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

pub(crate) fn retry_delay(attempt: u32) -> std::time::Duration {
    retry_backoff(attempt, backoff_entropy())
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
mod test_harness;

#[cfg(test)]
mod ceiling_decision_tests;

#[cfg(test)]
mod continuation_replay_tests;

#[cfg(test)]
mod stream_timeout_tests;

#[cfg(test)]
mod retry_backoff_tests;

#[cfg(test)]
mod retry_disposition_tests;

#[cfg(test)]
mod hydration_tests;

#[cfg(test)]
mod divergence_report_tests;

#[cfg(test)]
mod context_window_warning_tests;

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
    /// The kernel shell this call was dispatched to, if any. Only such a call
    /// can leave a local operation; another server's tool cannot, whatever it
    /// is called or returns.
    shell: Option<KernelShell>,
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
                shell: None,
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
                shell: None,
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
                shell: None,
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
                shell: None,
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
                shell: None,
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
    tool_ctx: &crate::mcp::CallContext,
    cancel: tokio_util::sync::CancellationToken,
) -> ToolDispatch {
    let (instance, tool) = match kernel.resolve_bound_tool(tool_name, tool_ctx).await {
        Ok(resolved) => resolved,
        Err(error) => return map_tool_dispatch_result(tool_name, Err(error)),
    };
    let shell = KernelShell::named(instance.as_str(), &tool);
    let result = kernel.call_resolved_tool(instance, tool, params, tool_ctx, cancel).await;
    ToolDispatch { shell, ..map_tool_dispatch_result(tool_name, result) }
}

fn pending_shell_operation_receipt(
    kernel: &Arc<Kernel>,
    documents: &SharedBlockStore,
    context_id: ContextId,
    tool_ctx: &crate::mcp::CallContext,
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
            notify: false, issuing_epoch: tool_ctx.inv.issuing_epoch(),
        context: context_id, principal: tool_ctx.inv.principal_id, actor: tool_ctx.inv.actor_id,
        source: command_source, tool: "shell", input: super::tool_command::operation_input(
            command_source, super::completion_notice::wake_on_completion_from_arguments(&arguments)),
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

#[allow(clippy::too_many_arguments)]
fn make_pending_shell_receipt(
    kernel: &Arc<Kernel>, documents: &SharedBlockStore, context_id: ContextId,
    tool_ctx: &crate::mcp::CallContext, shell: Option<KernelShell>, params: &str,
    ask_id: Option<&str>, content: &mut String, is_error: &mut bool, status: &mut Status,
) {
    if shell.is_none() || *status != Status::Waiting {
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
    yield_intent: Option<YieldIntent>,
}

impl ToolAnswer {
    fn ordinary(content: String, is_error: bool) -> Self {
        Self { content, is_error, yield_intent: None }
    }
}

/// Settle the placed answer of a call whose arguments did not parse with its
/// error, the way a dispatched call's result is settled.
fn answer_unparsed_call(
    documents: &SharedBlockStore, context_id: ContextId,
    call: kaijutsu_types::BlockId, answer: kaijutsu_types::BlockId, detail: String,
) -> crate::block_store::BlockStoreResult<(ToolAnswer, kaijutsu_types::BlockId)> {
    documents.settle_tool_result_as(context_id, &call, &answer, &detail, Default::default(),
        Status::Error, true, PrincipalId::system(), None, None)?;
    Ok((ToolAnswer::ordinary(detail, true), answer))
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
    Ok((ToolAnswer::ordinary(detail, true), answer))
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
    tool_name: &str, input: &serde_json::Value, tool_ctx: &crate::mcp::CallContext,
    cancel: tokio_util::sync::CancellationToken,
    call: kaijutsu_types::BlockId, result: kaijutsu_types::BlockId,
) -> crate::block_store::BlockStoreResult<(ToolAnswer, kaijutsu_types::BlockId)> {
    use crate::mcp::{InstanceId, KernelCallParams, ToolContent};
    debug_assert_eq!(tool_name, DONE_TOOL, "only `done` skips the binding for a signoff");
    let mut ctx = tool_ctx.clone();
    ctx.inv.context_id = Some(context_id);
    ctx.inv.tool_call = Some(call);
    ctx.publishes_pair = true;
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
    Ok((ToolAnswer::ordinary(text, is_error), result))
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
#[allow(clippy::too_many_arguments)]
async fn dispatch_recorded_tool_result(
    documents: &SharedBlockStore, context_id: ContextId, kernel: &Arc<Kernel>,
    tool_name: &str, input: &serde_json::Value, tool_ctx: &crate::mcp::CallContext,
    cancel: tokio_util::sync::CancellationToken, interrupt: &ContextInterruptState,
    call: kaijutsu_types::BlockId, result: kaijutsu_types::BlockId,
) -> crate::block_store::BlockStoreResult<(ToolAnswer, kaijutsu_types::BlockId)> {
    tokio::task::yield_now().await;

    let mut tool_ctx = tool_ctx.clone();
    tool_ctx.publishes_pair = true;
    tool_ctx.inv.tool_call = Some(call);
    let params = input.to_string();
    let mut approved_retry: Option<(String, crate::mcp::InstanceId, String)> = None;
    loop {
        let ToolDispatch { mut content, mut is_error, status: mut settled_status, payload, ask_id, shell } =
            match approved_retry.take() {
                None => dispatch_and_map_tool_result(kernel, tool_name, &params, &tool_ctx, cancel.clone()).await,
                // A held approval covers only its recorded `(instance, tool)`
                // pair. Re-check resolution and spend the answer on mismatch
                // or lost authority before any hook or server can run.
                Some((ask, expected_instance, expected_tool)) => {
                    match kernel.resolve_bound_tool(tool_name, &tool_ctx).await {
                        Ok((instance, tool)) if instance == expected_instance && tool == expected_tool => {
                            let shell = KernelShell::named(instance.as_str(), &tool);
                            let call_result = kernel.call_resolved_tool(instance, tool, &params, &tool_ctx, cancel.clone()).await;
                            if matches!(
                                &call_result,
                                Err(McpError::CapabilityDenied { .. }
                                    | McpError::InstanceNotFound(_)
                                    | McpError::BindingUnavailable { .. })
                            ) {
                                super::approval_resume::spend_unrun_answer(kernel, &ask);
                            }
                            ToolDispatch { shell, ..map_tool_dispatch_result(tool_name, call_result) }
                        }
                        Ok((instance, tool)) => {
                            super::approval_resume::spend_unrun_answer(kernel, &ask);
                            let denial = format!(
                                "Approval {ask} covered {expected_instance}.{expected_tool}, but `{tool_name}` \
                                 now resolves to {instance}.{tool}; nothing was run. The approval is spent. \
                                 Call `{tool_name}` again if you intend to use {instance}.{tool}."
                            );
                            documents.settle_tool_result_as(context_id, &call, &result, &denial, Default::default(),
                                Status::Error, true, PrincipalId::system(), None, None)?;
                            return Ok((ToolAnswer::ordinary(denial, true), result));
                        }
                        Err(error) => {
                            super::approval_resume::spend_unrun_answer(kernel, &ask);
                            let denial = format!(
                                "Approval {ask} covered {expected_instance}.{expected_tool}, but `{tool_name}` \
                                 cannot be reached by this context ({error}); nothing was run. The approval is spent."
                            );
                            documents.settle_tool_result_as(context_id, &call, &result, &denial, Default::default(),
                                Status::Error, true, PrincipalId::system(), None, None)?;
                            return Ok((ToolAnswer::ordinary(denial, true), result));
                        }
                    }
                }
            };
        // A held ask, its worker and a later replay cannot claim this slot.
        // Keep the typed result local until the answer has actually persisted.
        let staged = tool_ctx.yield_intent.take().and_then(|sink| sink.lock().take());
        let refusal = kernel.held_asks().refusal();
        // A background call holds only until its answer: the worker releases
        // it when the approved command starts, and the result is a running
        // receipt, or the denial. Hold before the receipt publishes the
        // operation's `Waiting` pair.
        // The shell tool answers a gated background call with a waiting receipt
        // and has already published the operation, so an answer can race the
        // hold: the worker checks for a holder under the lock it claims with, so
        // a hold registered after that claim finds the ask redeemed instead.
        // Another server's call never gets this hold or a receipt, even when
        // its text reads like a waiting receipt.
        let background = shell.is_some() && runs_in_background(&params);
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
        make_pending_shell_receipt(kernel, documents, context_id, &tool_ctx, shell, &params,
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
        let yield_intent = staged.filter(|_| !is_error && settled_status == Status::Done && ask_id.is_none()
            && envelope.as_ref().is_some_and(|env| env.status == kaijutsu_types::shell_envelope::ShellStatus::Done
                && env.exit_code == Some(0)));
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
                Some(Ok((instance, tool))) => {
                    approved_retry = Some((ask.to_owned(), instance, tool));
                    continue;
                }
                Some(Err(denial)) => {
                    documents.settle_tool_result_as(context_id, &call, &result, &denial, Default::default(),
                        Status::Error, true, PrincipalId::system(), None, None)?;
                    return Ok((ToolAnswer::ordinary(denial, true), result));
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
        return Ok((ToolAnswer { content: model_content, is_error, yield_intent }, anchor));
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
            ToolAnswer::ordinary(content, block.is_error)
        }
        _ => ToolAnswer {
            yield_intent: None,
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

/// Total prompt size (including cache hits and writes across every provider)
/// for OTel metrics, spans, and context-usage gauges.
///
/// Anthropic excludes `cache_read_input_tokens` and `cache_creation_input_tokens`
/// from `input_tokens`; OpenAI-compatible, DeepSeek, Gemini, and Council
/// already include cached tokens inside `input_tokens`. SQLite's `turns` rows
/// deliberately store `raw.input` untouched so `pricing.rs`'s `InputStyle`
/// never double-bills.
pub(crate) fn total_prompt_tokens(
    raw: &crate::RawUsage,
    extra: &Option<crate::llm::UsageExtra>,
) -> u64 {
    let is_claude = matches!(extra, Some(crate::llm::UsageExtra::Claude(_)));
    raw.input + if is_claude { raw.cache_read + raw.cache_write } else { 0 }
}

/// Adds one provider call's spend to the turn's `turns` row (`turn_id`; `None`
/// for a call no row records) and to the meter, and returns its raw counts.
/// The row sums every call's raw counts: each call is spend. A call that
/// reported no counts spent nothing we know of and leaves the row as it is.
/// A turn's inferences and a one-shot prompt both record through here. `role`
/// is what the call was for, as the meter's `kaijutsu.role`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_turn_spend(
    kernel_db: &parking_lot::Mutex<KernelDb>,
    turn_id: Option<kaijutsu_types::TurnId>,
    role: &'static str,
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
    // `input` is normalized to total prompt tokens across all providers so
    // `cache_read / input` and `gen_ai.client.prompt_cache.hit_ratio` compare
    // apples-to-apples between Claude and OpenAI/Gemini/DeepSeek/Council.
    let total_input = total_prompt_tokens(&raw, extra);
    kaijutsu_telemetry::record_llm_usage(
        provider_name,
        model_name,
        role,
        kaijutsu_telemetry::TokenCounts {
            input: total_input,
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
    call_span: &tracing::Span,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    extra: &Option<crate::llm::UsageExtra>,
    stop_reason: &Option<String>,
) -> Result<(), StreamFailure> {
        use crate::llm::UsageExtra;
        // A write that fails fails the turn.
        let raw = record_turn_spend(
            kernel_db, records_turn.then_some(turn_id), "turn", provider_name, model_name,
            input_tokens, output_tokens, extra,
        ).map_err(|error| StreamFailure::TurnRecord(error.to_string()))?;
        let (cache_read, cache_write, reasoning) = (raw.cache_read, raw.cache_write, raw.reasoning);
        let total_input_tokens = total_prompt_tokens(&raw, extra);
        let out_tokens = output_tokens.unwrap_or(0);

        // Record per-call usage once on this step's `llm.call` child span so
        // intermediate tool-loop cache hits/misses are observable individually.
        call_span.record("llm.usage.input_tokens", total_input_tokens);
        call_span.record("llm.usage.output_tokens", out_tokens);
        call_span.record("llm.usage.cache_read_tokens", cache_read);
        call_span.record("llm.usage.cache_write_tokens", cache_write);
        call_span.record("llm.usage.reasoning_tokens", reasoning);
        if let Some(reason) = stop_reason {
            call_span.record("llm.response.stop_reason", reason.as_str());
        }

        // The turn span gets this call's usage at turn exit, once
        // (`TurnUsageOnSpan`); a later call replaces it.
        usage_on_span.last = Some(TurnUsage {
            input_tokens: total_input_tokens,
            output_tokens: out_tokens,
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
                output_tokens: out_tokens as i64,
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

// Automatic turns share their explicit drive's epoch. A terminal disposition
// closes that chain, not a newer drive and not the operations or their receipts.
fn settle_continuation(
    kernel_db: &parking_lot::Mutex<KernelDb>,
    context_id: ContextId,
    continuation_epoch: Option<i64>,
    disposition: &Disposition,
) -> crate::kernel_db::KernelDbResult<()> {
    let Some(epoch) = continuation_epoch else { return Ok(()) };
    let db = kernel_db.lock();
    let now = kaijutsu_types::now_millis() as i64;
    match disposition {
        Disposition::Wake => Ok(()), // The interest and yield stamp committed together.
        Disposition::Ordinary => {
            db.record_continuation_yield(context_id, epoch, now)?;
            Ok(())
        }
        Disposition::Retained | Disposition::Report(_) => db.in_transaction(|db| {
            if db.continuation_epoch(context_id)? == Some(epoch) {
                db.sign_off_continuation(context_id, now)?;
            }
            Ok(())
        }),
    }
}

/// Everything one model turn is given. The turn's lease is passed beside it,
/// since `process_llm_stream` keeps it past the stream.
pub(super) struct TurnParams {
    provider: Arc<Provider>,
    documents: SharedBlockStore,
    context_id: ContextId,
    model_name: String,
    kernel: Arc<Kernel>,
    kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    tools: Vec<ToolDefinition>,
    /// The block the turn's output is anchored after.
    after_block_id: kaijutsu_types::BlockId,
    system_prompt: String,
    max_output_tokens: Option<u64>,
    /// The binding's context window; `None` shows as unknown.
    context_window: Option<u64>,
    /// This backend's total and idle guards (`StreamTimeouts::resolve`).
    stream_timeouts: StreamTimeouts,
    /// The binding slot's optional parameters. An unset one is omitted from
    /// the request.
    tunables: SlotTunables,
    conversation_cache: Arc<ConversationCache>,
    /// The requester authors the TurnFlow outcome event; provider blocks
    /// use the performing character carried by tool_ctx.
    user_principal_id: PrincipalId,
    /// Resolved once when the turn begins. Tool calls receive IDs in their
    /// CallContext, but character names belong on the turn span only: no
    /// per-tool character database reads.
    provenance: Option<TurnProvenance>,
    tool_ctx: crate::mcp::CallContext,
    pub(super) interrupt: Arc<ContextInterruptState>,
    /// Who asked for the turn (see `spawn_llm_for_prompt`). Rides onto every
    /// terminal `TurnFlow` this stream publishes; the publish itself is
    /// unconditional. It fires at actual stream end with the real output block
    /// id, not at spawn racing the model.
    origin: TurnOrigin,
    continuation_epoch: Option<i64>,
    /// A console assist turn takes no automatic inference beyond what its
    /// tool calls need: no retry, no ceiling or pause continuation, no done
    /// nudge and no follow-up turn. A failure ends the turn with its error.
    assist: bool,
    /// Recheck the claimed reply wake before the first provider request.
    selection_start: bool,
}

#[cfg(test)]
pub(super) fn process_llm_stream(
    params: TurnParams,
    turn_lease: TurnLease,
) -> impl std::future::Future<Output = ()> {
    process_llm_stream_with_permit(params, turn_lease, super::worker::SlotPermit::none())
}

#[tracing::instrument(
    name = "llm.turn",
    skip_all,
    fields(
        llm.provider = params.provider.name(),
        llm.model = %params.model_name,
        context.id = %params.context_id,
        principal.id = %params.user_principal_id,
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
pub(super) async fn process_llm_stream_with_permit(
    params: TurnParams,
    turn_lease: TurnLease,
    mut permit: super::worker::SlotPermit,
) {
    let documents = params.documents.clone();
    let kernel = params.kernel.clone();
    let kernel_db = params.kernel_db.clone();
    let conversation_cache = params.conversation_cache.clone();
    let interrupt = params.interrupt.clone();
    let TurnParams {
        context_id, after_block_id, user_principal_id, origin, continuation_epoch, assist, selection_start, ..
    } = params;
    let turn_id = turn_lease.id();
    let records_turn = params.provenance.is_some();
    if !assist && !selection_start {
        crate::runtime::summarizer::spawn_user_prompt_gloss(&kernel, context_id, after_block_id);
    }
    let panic_anchor = after_block_id;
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
            params, &mut *mailbox, &turn_lease,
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
    let selection_unstarted = selection_start && {
        let reason = match &outcome {
            Ok(TurnFlow::Failed { error, .. }) => error.as_str(),
            _ => "turn ended before reply wake inference was admitted",
        };
        super::selection_wake::startup_stopped(&kernel_db.lock(), turn_id, reason).unwrap_or_else(|error| {
            tracing::warn!(%context_id, %error, "could not settle reply wake startup");
            true
        })
    };
    let (cleanup, mut cleanup_panic) = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| turn_lease.settle_blocks(&documents))) {
        Ok(result) => (result, None),
        Err(panic) => (Err("block cleanup panicked; the document may require recovery".into()), Some(panic)),
    };
    let can_record_diagnostic = cleanup.is_ok();
    // Signoff arbitration ended with ingress. Settle before unregistering so
    // pending, closing and idle deliveries all consult the same durable fence.
    let disposition = turn_lease.take_disposition();
    if !selection_unstarted && let Err(error) = settle_continuation(&kernel_db, context_id, continuation_epoch, &disposition) {
        // A fresh or claimed epoch has no yield stamp. Never fall back to
        // setting one when signoff failed: that would authorize a paid wake.
        tracing::error!(%context_id, ?continuation_epoch, %error, "could not settle continuation");
    }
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
            let ending = match disposition {
                _ if selection_unstarted => None,
                Disposition::Report(report) if rotation.is_some() => crate::rc::DoneInfo::from_signoff(&event, report),
                Disposition::Report(report) => crate::rc::DoneInfo::from_ending(&event, origin, Some(report), turn_lease.refused()),
                Disposition::Wake | Disposition::Retained if matches!(&event, TurnFlow::Completed { .. }) => None,
                Disposition::Wake | Disposition::Retained | Disposition::Ordinary =>
                    crate::rc::DoneInfo::from_ending(&event, origin, None, turn_lease.refused()),
            };
            let interrupt = turn_lease.interrupt();
            let late = turn_lease.finish(&event).await;
            // Release this turn's pool admission permit once the turn lease has
            // finished, before settling a deferred `--continue` rotation or
            // waking undelivered input / selection wakes, so a 32/32 saturated
            // `Turn` pool hands this turn's own slot to its successor.
            permit.release();
            let can_follow_up = !assist
                && !interrupt.cancel.is_cancelled() && !interrupt.stop_after_turn.load(std::sync::atomic::Ordering::Relaxed)
                && !matches!(event, TurnFlow::Completed { reason: TurnStopReason::Cancelled { .. }, .. });
            let mut follow_up = can_follow_up && rotation.is_none() && !interrupt.signoff_requested();
            if follow_up && let Some(mailbox) = mailbox.as_deref() {
                for input in late {
                    if !mailbox.has_seen(&input.block) && !undelivered.iter().any(|prior| prior.block == input.block) {
                        undelivered.push(input);
                    }
                }
            }
            kernel.turn_flows().publish(event);
            if let Some(ending) = ending {
                super::rc_lifecycle::fire_done(&kernel, context_id, panic_anchor, ending).await;
            }
            if let Some((rotation, settlement)) = rotation {
                settle_rotation(&kernel, rotation).await;
                // A committed rotation archived the predecessor and retired its
                // epoch atomically. On abort, recheck deferred wakes against the
                // original deadline; a terminal report still closes that epoch.
                undelivered.extend(settlement.release());
                follow_up = can_follow_up && matches!(kernel_db.lock().get_context(context_id),
                    Ok(Some(row)) if !row.is_archived() && row.context_state == kaijutsu_types::ContextState::Live);
            }
            // An assist turn restarts nothing: input it never delivered waits
            // for the person's next assisted submit.
            if follow_up
                && let Some(panic) = wake_undelivered_input(&kernel, &documents, context_id, undelivered).await
            {
                cleanup_panic.get_or_insert(panic);
            }
            if follow_up && cleanup_panic.is_none() && continuation_epoch.is_some() {
                super::selection_wake::reconsider(&kernel, context_id).await;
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
                turn_id, context_id, principal_id: user_principal_id, error, origin,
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
            drop(turn_lease.finish(&event).await);
            permit.release();
            kernel.turn_flows().publish(event);
            if let Some((rotation, _settled)) = rotation {
                settle_rotation(&kernel, rotation).await;
            }
            std::panic::resume_unwind(panic);
        }
    }
}

async fn run_llm_stream(
    params: TurnParams,
    mailbox: &mut crate::ConversationMailbox,
    turn_lease: &TurnLease,
) -> Result<TurnFlow, StreamFailure> {
    let TurnParams {
        provider, documents, context_id, model_name, kernel, kernel_db, mut tools, mut after_block_id,
        system_prompt, max_output_tokens, context_window, stream_timeouts, tunables,
        conversation_cache, user_principal_id, provenance, mut tool_ctx, interrupt, origin,
        continuation_epoch, assist, mut selection_start,
    } = params;
    let turn_id = turn_lease.id();
    tool_ctx.inv.bind_turn(turn_id, continuation_epoch);
    // A turn started by `prepare_admitted_turn` has a `turns` row; the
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
    let actor_principal = tool_ctx.inv.actor_id;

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
    if let Some(base) = tunables.effort.as_deref()
        && crate::llm::effort::supports_updates(provider.kind(), &model_name)
    {
        change_effort(&documents, context_id, &after_block_id, base, &model_name, hydration_policy)?;
    }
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
    // Media slots (`docs/contexts.md`): matching -> native bytes, other -> shadow/marker,
    // absent -> the turn's own model where it reads the type, else marker.
    let mut media_slots = match crate::model_resolution::turn_media_slots(&kernel_db.lock(), context_id) {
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
    media_slots.default_to_turn_model(provider.model_reads_images(&model_name));
    {
        let cas: std::sync::Arc<dyn crate::ContentStore> = kernel.cas().clone();
        crate::llm::resolve_turn_media(
            &mut messages,
            cas,
            Some(conversation_cache.media_cache()),
            &kernel_db,
            &documents,
            &media_slots,
            context_id,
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

    // Deliver the notice through the same mailbox as other kernel instructions.
    // It can join an existing system-message tool result; never inject a second
    // text copy or spend a separate turn to display it.
    let mut carried_input: Vec<kaijutsu_types::BlockId> = Vec::new();
    match actor_reminders::emit(&documents, context_id, &messages, context_window) {
        Ok(true) => {
            deliver_live_input(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id,
                mailbox, conversation_cache.media_cache(), &mut messages, &mut after_block_id,
                &mut carried_input, Delivery::Instruction).await?;
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(%context_id, "could not record the context reminder: {e}"),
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
    let history_len = messages.len();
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
    // An assist turn sends each request once: a failure is the turn's end.
    let max_retries = if assist { 0 } else { MAX_LLM_RETRIES };
    // Transient mid-stream cuts sent again so far, against `MAX_LLM_RETRIES`.
    let mut stream_retries: u32 = 0;

    // Track last inserted block for ordering - each new block goes after the previous
    let mut last_block_id = after_block_id;
    // Exact final model text for the turn event and any admitted score handoff.
    // A tool-only turn has no text output; consumers must not substitute the tail.
    let mut output_block_id: Option<kaijutsu_types::BlockId> = None;
    // Structured stop reason for `TurnFlow::Completed`; every loop `break` sets this.
    let mut stop_reason_out = TurnStopReason::EndTurn;
    // A retry still needs the same wake. A completed inference ends that
    // obligation, even when its tools require another ordinary request.
    let mut completion_wake: Option<super::completion_notice::LiveCompletion> = None;
    let mut signoff: Option<SignoffSurface> = None;
    let mut signoff_call = false;

    // Hosted calls this turn made, by provider id, for their results: a
    // reply paused inside the provider's loop gets its result in the next.
    let mut hosted_calls: std::collections::HashMap<String, kaijutsu_types::BlockId> = std::collections::HashMap::new();
    let mut hosted_answered: std::collections::HashSet<String> = std::collections::HashSet::new();
    // A paused reply, last in `messages` while its continuation streams; the
    // continuation joins it, so the turn holds one reply as hydration does.
    let mut paused_reply: Vec<ContentBlock> = Vec::new();
    let mut loaded_blocks = tool_loaded_count(&documents, context_id);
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
                        .is_none_or(|g| g.vibe)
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
        build_opts.history_len = Some(history_len);
        if let Some(stats) = live_council {
            build_opts = build_opts.with_live_council(stats);
        }

        // `retry_disposition` decides which startup failures keep the
        // bounded backoff and which are permanent refusals that stop after
        // one attempt. A mid-stream error is sent again only when the
        // provider marked it transient and the attempt wrote no block; see
        // the `StreamEvent::Error` arm below.
        let call_span = tracing::info_span!(
            "llm.call",
            step = iteration,
            llm.provider = provider.name(),
            llm.model = %model_name,
            llm.usage.input_tokens = tracing::field::Empty,
            llm.usage.output_tokens = tracing::field::Empty,
            llm.usage.cache_read_tokens = tracing::field::Empty,
            llm.usage.cache_write_tokens = tracing::field::Empty,
            llm.usage.reasoning_tokens = tracing::field::Empty,
            llm.response.stop_reason = tracing::field::Empty,
        );

        let mut stream = {
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                step_attempt += 1;
                // A refused control list records no inference request.
                let stamp = if controls_refusal.is_some() {
                    Ok(None)
                } else if std::mem::take(&mut selection_start) {
                    match super::selection_wake::start_inference(&kernel, turn_id, &interrupt.cancel,
                        |block| mailbox.has_seen(&block)).await {
                        Ok(true) => Ok(Some(true)),
                        Ok(false) => return Err(StreamFailure::TurnRecord("reply wake closed before inference".into())),
                        Err(error) => return Err(StreamFailure::TurnRecord(error.to_string())),
                    }
                } else if let Some(wake) = &completion_wake {
                    let Some(window) = super::completion_notice::LiveCompletion::window_ms(&kernel, context_id).await else {
                        break 'agentic;
                    };
                    if !takes_live_input(&interrupt, turn_lease) {
                        stop_reason_out = TurnStopReason::Cancelled { immediate: interrupt.cancel.is_cancelled() };
                        break 'agentic;
                    }
                    wake.admit(&kernel_db.lock(), context_id, window).map(Some)
                } else {
                    continuation_epoch.map(|epoch| kernel_db.lock().admit_inference_request(
                        context_id, epoch, kaijutsu_types::now_millis() as i64,
                    )).transpose()
                };
                let started = match stamp {
                    Ok(_) if controls_refusal.is_some() => Err(LlmError::InvalidRequest(
                        controls_refusal.clone().unwrap_or_default(),
                    )),
                    Ok(Some(false)) if completion_wake.is_some() => break 'agentic,
                    Ok(Some(false)) => Err(LlmError::InvalidRequest(
                        "The continuation closed after performer reassignment; this inference request was not started.".into()
                    )),
                    Ok(_) => {
                        // A step resent after a mid-stream cut keeps the
                        // previous attempt's deadline: never start the stream
                        // after it, and race the startup (WS handshake, first
                        // event) against it so a resend cannot hang past the
                        // step.
                        if step_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                            Err(step_timeout_error(stream_timeouts.request))
                        } else {
                            tokio::select! {
                                biased;
                                _ = interrupt.cancel.cancelled() => {
                                    stop_reason_out = TurnStopReason::Cancelled { immediate: true };
                                    break 'agentic;
                                }
                                _ = step_deadline_elapsed(step_deadline) => {
                                    Err(step_timeout_error(stream_timeouts.request))
                                }
                                result = tracing::Instrument::instrument(
                                    provider.stream(
                                        build_opts.clone().with_trace(request_trace.at_step(iteration).at_attempt(step_attempt)),
                                        messages.clone(),
                                    ),
                                    call_span.clone(),
                                ) => result,
                            }
                        }
                    }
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
                    Err(e) => {
                        // A step resent after a mid-stream cut keeps its original
                        // deadline; never start or wait past it.
                        let remaining = step_deadline
                            .and_then(|deadline| deadline.checked_duration_since(tokio::time::Instant::now()));
                        let within_step = step_deadline.is_none() || remaining.is_some_and(|left| !left.is_zero());
                        let can_retry = attempt <= max_retries
                            && !signoff_call
                            && retry_disposition(&e) == RetryDisposition::Transient
                            && within_step;
                        if can_retry {
                            let delay = remaining.map_or_else(|| retry_delay(attempt), |left| retry_delay(attempt).min(left));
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
                            if !step_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                                continue;
                            }
                            // The backoff spent the step: report this failure below.
                        }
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
                        if let Err(error) = documents.insert_error_block_as(
                            context_id,
                            &last_block_id,
                            &payload,
                            payload.summary_line(),
                            Some(PrincipalId::system()),
                        ) {
                            tracing::error!(%context_id, %error, "the turn's error block was not written");
                        }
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
                    documents.append_stream_text_as(context_id, &block_id, &text, Some(actor_principal))?;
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
                    documents.append_stream_text_as(context_id, &block_id, &text, Some(actor_principal))?;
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
                    hosted_answered.insert(call_id.clone());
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
                    crate::runtime::summarizer::spawn_tool_call_gloss(&kernel, context_id, call, &name, &input);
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
                        &call_span,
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
                        if let Err(error) = documents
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
                            .and_then(|bid| documents.set_ephemeral(context_id, &bid, true))
                        {
                            tracing::error!(%context_id, %error, "the interrupt notice was not written");
                        }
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
                            &call_span,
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
                    // A stream cut before its terminal event resends here too: local tool
                    // execution happens only after `Done`, so held calls a cut discarded
                    // never ran; committed results already ride in `messages`, so the
                    // resend repeats no local tool effect. Any block this attempt wrote
                    // (partial text, a hosted call or result committed at item.done)
                    // advances `last_block_id` and blocks the resend. A provider-side
                    // hosted call started before its `item.done` is unobservable on EOF
                    // and may run again; that is the residual cost of the resend.
                    let remaining = total_deadline.deadline().checked_duration_since(tokio::time::Instant::now());
                    if last_block_id == attempt_start_block
                        && !signoff_call
                        && stream_retries < max_retries
                        && mid_stream_cut_is_resendable(&err)
                        && remaining.is_some_and(|left| !left.is_zero())
                    {
                        stream_retries += 1;
                        // Never sleep past the step's remaining budget; a resend that
                        // starts at the deadline cannot finish inside it.
                        let delay = remaining.map_or_else(|| retry_delay(stream_retries), |left| retry_delay(stream_retries).min(left));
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
                        if tokio::time::Instant::now() < total_deadline.deadline() {
                            resending = true;
                            continue 'agentic;
                        }
                        // The backoff spent the step's budget: fall through and report
                        // this failure without opening another stream.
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
                    if let Err(error) = &error_block {
                        tracing::error!(%context_id, %error, "the turn's error block was not written");
                    }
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
        completion_wake = None;
        if let Some(epoch) = continuation_epoch && (iteration == 1 || !carried_input.is_empty())
            && let Err(error) = super::selection_wake::coalesce(&kernel_db.lock(), context_id, epoch, turn_id,
                |block| carried_input.contains(&block) || mailbox.has_seen(&block))
        {
            tracing::warn!(%context_id, %error, "could not coalesce a delivered reply wake");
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
                if !assist && pause_continuations < MAX_PAUSE_CONTINUATIONS {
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
            // The turn ends paused: the provider ran each call still open,
            // and only its result never arrived. Left `Running`, settling
            // the turn would mark it `Error`.
            if paused {
                for (id, call) in &hosted_calls {
                    if !hosted_answered.contains(id) {
                        documents.set_status(context_id, call, Status::Done)?;
                    }
                }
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
                ceiling: output_ceiling_hit && !assist,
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
            if runs_to_done && !assist && !output_ceiling_hit && done_nudges < MAX_DONE_NUDGES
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
            if takes_live_input(&interrupt, turn_lease) {
                match deliver_live_input(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id,
                    mailbox, conversation_cache.media_cache(), &mut messages, &mut last_block_id, &mut carried_input,
                    Delivery::FinalInference(continuation_epoch)).await?
                {
                    Delivered::Nothing => {}
                    Delivered::Independent => continue 'agentic,
                    Delivered::Completion(wake) => {
                        completion_wake = Some(wake);
                        continue 'agentic;
                    }
                }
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
        // Only the sole offered writable shell gets a private staging slot.
        // A visible name alone is not proof of which server will run the call.
        tool_ctx.yield_intent = None;
        if let [call] = tool_calls.as_slice()
            && !assist && !signoff_call && !interrupt.signoff_requested()
            && !assistant_content.iter().any(|part| matches!(part, ContentBlock::HostedCall { .. }))
            && call.unparsed.is_none() && tool_ctx.inv.context_id == Some(context_id)
            && tool_ctx.inv.turn == Some(turn_id) && offered.iter().any(|tool| tool.name == call.name)
            && let (tool, Some(instance)) = resolve_tool(&call.name)
            && instance.as_str() == crate::mcp::servers::ShellServer::INSTANCE
            && tool == crate::mcp::servers::ShellServer::TOOL
            && !runs_in_background(&call.input.to_string())
            && kernel.client_placement_hold(context_id).is_ok()
        {
            tool_ctx.yield_intent = Some(Arc::new(parking_lot::Mutex::new(None)));
        }

        // `propose` calls of a console assist: a successful one ends the turn
        // below, like `done`. The call is matched by the instance and tool it
        // resolves to, so a qualified visible name still counts.
        let propose_calls: Vec<String> = tool_calls.iter()
            .filter(|pending| pending.unparsed.is_none())
            .filter(|pending| {
                let (tool, instance) = resolve_tool(&pending.name);
                tool == super::console_assist::PROPOSE_TOOL
                    && instance.is_some_and(|instance| instance.as_str() == super::console_assist::ASSIST_INSTANCE)
            })
            .map(|pending| pending.id.clone())
            .collect();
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
                    }, anchor, result.yield_intent)),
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
        let mut staged = None;
        for result in results {
            let (content, anchor, intent) = result?;
            if intent.is_some() { staged = intent; }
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

        // A `propose` that succeeded left a proposal for the owner. Whatever
        // else the batch did, the turn ends after it: the next step is the
        // owner's decision, not another inference.
        let proposed = tool_results.iter().any(|result| matches!(result,
            ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if propose_calls.contains(tool_use_id)));

        let sole_success = matches!(tool_results.as_slice(), [ContentBlock::ToolResult { is_error: false, .. }]);
        messages.push(LlmMessage::tool_results(tool_results));

        // Recheck after persistence. A signoff may arrive during that check;
        // commit_yield arbitrates under the ingress lock before we leave the loop.
        let mut yield_refused = None;
        if let Some(intent) = staged.filter(|_| sole_success && !signoff_call && !interrupt.signoff_requested()) {
            if let YieldIntent::PreparedWake(interest) = &intent {
                let armed = match interest.settlement_inputs(&kernel).await {
                    Ok((config, window)) => {
                        let db = kernel_db.lock();
                        kernel.turns().commit_yield_with(turn_lease, Disposition::Wake, |delivered| {
                            interest.arm(&db, &config, window, |block| delivered.contains(&block) || mailbox.has_seen(&block))
                        }).map_err(|e| e.to_string())
                    }
                    Err(error) => Err(error),
                };
                match armed {
                    Ok(true) => break,
                    Ok(false) => yield_refused = Some("the turn was interrupted or handed off".to_string()),
                    Err(error) => yield_refused = Some(error),
                }
            } else {
                let authorized = !matches!(&intent, YieldIntent::Report { .. })
                    || can_report_yield(&kernel, context_id, actor_principal).await;
                // Order the claim against archive, without holding a database
                // guard across the broker's asynchronous authority check.
                let db = kernel_db.lock();
                if authorized && let Some(epoch) = continuation_epoch
                    && matches!(db.continuation_epoch(context_id), Ok(Some(current)) if current == epoch)
                    && matches!(db.continuation_interrupt(context_id), Ok(None))
                    && matches!(db.context_placement(context_id), Ok(crate::kernel_db::ContextPlacement::Kernel))
                    && let Ok(Some(row)) = db.get_context(context_id)
                    && !row.is_archived() && row.context_state == kaijutsu_types::ContextState::Live
                    && row.performer == Some(actor_principal)
                    && kernel.turns().commit_yield(turn_lease, intent)
                {
                    break;
                }
                yield_refused = Some("check the turn's authority before retrying".to_string());
            }
        }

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
        if let Some(reason) = yield_refused && !interrupt.stop_waiting.is_cancelled() {
            instruct(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id, mailbox,
                conversation_cache.media_cache(), &mut messages, &mut last_block_id, &mut carried_input,
                &format!("kj yield was not accepted at settlement: {reason}. No wake or report was scheduled.")).await?;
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
        if proposed {
            tracing::info!(%context_id, "The console assist proposed; the turn ends");
            break;
        }
        // Input that arrived during this round joins here, after its
        // results: the next request already extends the cached prefix here.
        if takes_live_input(&interrupt, turn_lease) {
            deliver_live_input(&kernel, &documents, &kernel_db, &media_slots, context_id, turn_id, mailbox,
                conversation_cache.media_cache(), &mut messages, &mut last_block_id,
                &mut carried_input, Delivery::ToolRound).await?;
        }
        let current_loaded_blocks = tool_loaded_count(&documents, context_id);
        if current_loaded_blocks > loaded_blocks {
            loaded_blocks = current_loaded_blocks;
            match build_tool_definitions(&kernel, context_id, user_principal_id).await {
                Ok(rebuilt) => {
                    mailbox.set_instruction_form(if rebuilt.iter().any(|tool| tool.name == SYSTEM_MESSAGES_TOOL) {
                        InstructionForm::SystemMessagesTool
                    } else {
                        InstructionForm::SystemText
                    });
                    tools = rebuilt;
                }
                Err(e) => tracing::warn!(%context_id, "could not rebuild loaded tools mid-turn: {e}"),
            }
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
mod closing_completion_tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
    use crate::runtime::{completion_notice, tool_command};

    #[tokio::test]
    async fn terminal_yield_retires_earlier_work_without_losing_completion_evidence() {
        use super::super::turn_state::{LiveInput, Wake};
        use kaijutsu_types::shell_envelope::ShellStatus;

        for mode in ["inert", "report", "done", "signoff"] {
            let dispatcher = test_dispatcher_persistent().await;
            let kernel = dispatcher.kernel();
            let actor = PrincipalId::new();
            let context = register_context(&dispatcher, Some("terminal-yield"), None, actor);
            kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(PrincipalId::new())).unwrap();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let now = kaijutsu_types::now_millis() as i64;
            let epoch = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
            let mut call = crate::mcp::CallContext::new(actor, context, kaijutsu_types::SessionId::new(), kernel.id());
            call.inv.bind_turn(kaijutsu_types::TurnId::new(), Some(epoch));
            let mut sources = Vec::new();
            // One automatic turn starts the operations, the next ends the assignment.
            for _ in 0..2 {
                let db = kernel.kernel_db().lock();
                assert!(db.record_continuation_request(context, epoch, now).unwrap());
                assert!(db.record_continuation_yield(context, epoch, now).unwrap());
                assert!(db.claim_automatic_resume(context, epoch, now, 60_000).unwrap());
                drop(db);
                if sources.is_empty() {
                    for _ in 0..3 {
                        let receipt = tool_command::create_background_operation(kernel, &call, "never run", true).unwrap();
                        sources.push(completion_notice::Source::Shell(receipt.operation_id));
                    }
                }
            }
            assert!(kernel.kernel_db().lock().record_continuation_request(context, epoch, now).unwrap());
            let mut requested = kernel.turn_flows().subscribe("turn.requested");
            let lease = kernel.turns().begin(context);
            kernel.turns().open_ingress(context, lease.id(), lease.interrupt());
            let complete = |source: &completion_notice::Source| {
                let mut envelope = ShellEnvelope::new(ShellStatus::Done);
                envelope.exit_code = Some(0);
                envelope.stdout = "receipt evidence".into();
                assert!(kernel.shell_operations().complete(source.id(), envelope).unwrap());
            };
            let stop = tokio_util::sync::CancellationToken::new();
            complete(&sources[0]);
            completion_notice::deliver(kernel, &sources[0], &stop).await.unwrap();
            match mode {
                "inert" => assert!(kernel.turns().commit_yield(&lease, YieldIntent::Inert { reason: "waiting".into() })),
                "report" => assert!(kernel.turns().commit_yield(&lease, YieldIntent::Report {
                    status: crate::mcp::servers::turn::DoneStatus::Blocked, feedback: "need review".into(),
                })),
                _ => {
                    if mode == "signoff" {
                        use super::super::turn_state::{PendingRotation, SignoffAsk};
                        let reservation = kernel.turns().try_reserve_rotation(context).unwrap();
                        let rotation = PendingRotation {
                            predecessor: context, successor: ContextId::new(), name: "player".into(),
                            principal: actor, actor, reviewer: None, session: kaijutsu_types::SessionId::new(),
                            continue_successor: false,
                        };
                        assert!(matches!(kernel.turns().begin_rotation_signoff(context, reservation, rotation), SignoffAsk::Taken));
                        assert!(!kernel.turns().commit_yield(&lease, YieldIntent::Inert { reason: "discard".into() }));
                    }
                    lease.record_done(crate::rc::DoneReport { status: "done".into(), feedback: "checked".into() });
                }
            }
            let mut pending = kernel.turns().close_ingress(context, lease.id());
            assert_eq!(pending.len(), 1);
            complete(&sources[1]);
            completion_notice::deliver(kernel, &sources[1], &stop).await.unwrap();
            settle_continuation(kernel.kernel_db(), context, Some(epoch), &lease.take_disposition()).unwrap();
            let event = TurnFlow::Completed { turn_id: lease.id(), context_id: context, principal_id: actor,
                output_block_id: None, reason: TurnStopReason::EndTurn, origin: TurnOrigin::Autonomous };
            let rotation = lease.take_rotation();
            assert_eq!(rotation.is_some(), mode == "signoff");
            let late = lease.finish(&event).await;
            assert_eq!(late.len(), usize::from(mode != "signoff"));
            pending.extend(late);
            assert!(wake_undelivered_input(kernel, kernel.blocks(), context, pending).await.is_none());
            complete(&sources[2]);
            completion_notice::deliver(kernel, &sources[2], &stop).await.unwrap();
            assert!(requested.try_recv().is_none(), "{mode} restarted the assignment");
            assert_eq!(kernel.kernel_db().lock().continuation_epoch(context).unwrap(), None);
            for source in &sources {
                let notice = completion_notice::read(&kernel.kernel_db().lock(), source).unwrap().unwrap();
                assert_eq!(notice.epoch, Some(epoch));
                assert!(notice.block.is_some());
                let op = kernel.shell_operations().get(source.id(), context).unwrap().unwrap();
                assert_eq!(op.envelope.unwrap().stdout, "receipt evidence");
            }
            if mode != "signoff" {
                let block = kernel.blocks().insert_block_as(context, None, kernel.blocks().last_block_id(context).as_ref(),
                    Role::System, BlockKind::Notification, "explicit ping", Status::Done, ContentType::Plain, Some(actor)).unwrap();
                let ping = LiveInput { block,
                    wake: Wake::Ping { principal: actor } };
                assert!(wake_undelivered_input(kernel, kernel.blocks(), context, vec![ping]).await.is_none());
                assert!(matches!(requested.try_recv().unwrap().payload, TurnFlow::Requested { continuation_epoch: None, .. }));
            }
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    #[tokio::test]
    async fn terminal_yield_does_not_sign_off_a_new_explicit_epoch_or_another_context() {
        let dispatcher = test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let actor = PrincipalId::new();
        let context = register_context(&dispatcher, Some("old"), None, actor);
        let other = register_context(&dispatcher, Some("other"), None, actor);
        let now = kaijutsu_types::now_millis() as i64;
        let old = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
        let other_epoch = kernel.kernel_db().lock().begin_continuation(other, now).unwrap().epoch;
        let new = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
        settle_continuation(kernel.kernel_db(), context, Some(old), &Disposition::Retained).unwrap();
        assert_eq!(kernel.kernel_db().lock().continuation_epoch(context).unwrap(), Some(new));
        assert_eq!(kernel.kernel_db().lock().continuation_epoch(other).unwrap(), Some(other_epoch));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn rotation_fences_completion_until_abort_without_extending_the_window() {
        use super::super::turn_state::{PendingRotation, SignoffAsk};
        for terminal in [false, true] {
            let dispatcher = test_dispatcher_persistent().await;
            let kernel = dispatcher.kernel();
            let actor = PrincipalId::new();
            let context = register_context(&dispatcher, Some("leaving"), None, actor);
            kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(PrincipalId::new())).unwrap();
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let now = kaijutsu_types::now_millis() as i64;
            let epoch = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
            assert!(kernel.kernel_db().lock().record_continuation_request(context, epoch, now).unwrap());
            let mut call = crate::mcp::CallContext::new(actor, context, kaijutsu_types::SessionId::new(), kernel.id());
            call.inv.bind_turn(kaijutsu_types::TurnId::new(), Some(epoch));
            let receipt = tool_command::create_background_operation(kernel, &call, "never run", true).unwrap();
            let source = completion_notice::Source::Shell(receipt.operation_id);
            completion_notice::prepare(&kernel.kernel_db().lock(), &source, "finished").unwrap();
            let mut requested = kernel.turn_flows().subscribe("turn.requested");
            let lease = kernel.turns().begin(context);
            kernel.turns().open_ingress(context, lease.id(), lease.interrupt());
            let rotation = PendingRotation { predecessor: context, successor: ContextId::new(), name: "leaving".into(),
                principal: actor, actor, reviewer: None, session: kaijutsu_types::SessionId::new(),
                continue_successor: false };
            let reservation = kernel.turns().try_reserve_rotation(context).unwrap();
            assert!(matches!(kernel.turns().begin_rotation_signoff(context, reservation, rotation), SignoffAsk::Taken));
            if terminal { lease.record_done(crate::rc::DoneReport { status: "done".into(), feedback: "checked".into() }); }
            assert!(kernel.turns().close_ingress(context, lease.id()).is_empty());
            settle_continuation(kernel.kernel_db(), context, Some(epoch), &lease.take_disposition()).unwrap();
            let (_, settlement) = lease.take_rotation().unwrap();
            let event = TurnFlow::Completed { turn_id: lease.id(), context_id: context, principal_id: actor,
                output_block_id: None, reason: TurnStopReason::EndTurn, origin: TurnOrigin::Autonomous };
            assert!(lease.finish(&event).await.is_empty());
            assert!(kernel.turns().rotation_settling(context));
            completion_notice::deliver(kernel, &source, &tokio_util::sync::CancellationToken::new()).await.unwrap();
            let notice = completion_notice::read(&kernel.kernel_db().lock(), &source).unwrap().unwrap();
            let admission = kernel.request_turn(super::super::turn_request::TurnRequest {
                context_id: context, after_block_id: notice.block.unwrap(), principal_id: actor,
                continuation_epoch: Some(epoch), content: String::new(), score: None,
            }).unwrap();
            assert_eq!(admission, super::super::turn_request::TurnAdmission::AlreadyActive);
            assert!(requested.try_recv().is_none());
            assert!(!kernel.kernel_db().lock().automatic_resume_allowed(context, epoch, now + 61_000, 60_000).unwrap());
            // A failed archive leaves the predecessor live. Recheck the original
            // notice, never manufacture a fresh epoch or restart a signed-off one.
            let deferred = settlement.release();
            assert_eq!(deferred.len(), 1);
            assert!(wake_undelivered_input(kernel, kernel.blocks(), context, deferred).await.is_none());
            assert_eq!(requested.try_recv().is_some(), !terminal);
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    #[tokio::test]
    async fn terminal_yield_write_failure_never_marks_the_epoch_resumable() {
        let dispatcher = test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let context = register_context(&dispatcher, Some("write-failure"), None, PrincipalId::new());
        let now = kaijutsu_types::now_millis() as i64;
        let epoch = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
        assert!(kernel.kernel_db().lock().record_continuation_request(context, epoch, now).unwrap());
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(
            "CREATE TEMP TRIGGER refuse_signoff BEFORE UPDATE OF signed_off_at ON context_continuations
             BEGIN SELECT RAISE(ABORT, 'injected signoff failure'); END;"
        ).unwrap();
        let error = settle_continuation(kernel.kernel_db(), context, Some(epoch), &Disposition::Retained).unwrap_err();
        assert!(error.to_string().contains("injected signoff failure"), "{error}");
        assert!(!kernel.kernel_db().lock().claim_automatic_resume(context, epoch, now, 60_000).unwrap());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn durable_completion_between_close_and_finish_resumes_the_original_epoch_once() {
        let dispatcher = test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let actor = PrincipalId::new();
        let context = register_context(&dispatcher, Some("closing-completion"), None, actor);
        kernel.kernel_db().lock().assign_test_review(context, Some(actor), Some(PrincipalId::new())).unwrap();
        kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
        let now = kaijutsu_types::now_millis() as i64;
        let epoch = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
        kernel.kernel_db().lock().record_continuation_request(context, epoch, now).unwrap();
        let mut call = crate::mcp::CallContext::new(actor, context, kaijutsu_types::SessionId::new(), kernel.id());
        call.inv.bind_turn(kaijutsu_types::TurnId::new(), Some(epoch));
        let receipt = tool_command::create_background_operation(kernel, &call, "never run", true).unwrap();
        let source = completion_notice::Source::Shell(receipt.operation_id);
        completion_notice::prepare(&kernel.kernel_db().lock(), &source, "finished").unwrap();
        let mut requested = kernel.turn_flows().subscribe("turn.requested");
        let lease = kernel.turns().begin(context);
        kernel.turns().open_ingress(context, lease.id(), lease.interrupt());
        assert!(kernel.turns().close_ingress(context, lease.id()).is_empty());
        let stop = tokio_util::sync::CancellationToken::new();
        completion_notice::deliver(kernel, &source, &stop).await.unwrap();
        assert!(requested.try_recv().is_none());
        settle_continuation(kernel.kernel_db(), context, Some(epoch), &lease.take_disposition()).unwrap();
        let event = TurnFlow::Completed { turn_id: lease.id(), context_id: context, principal_id: actor,
            output_block_id: None, reason: TurnStopReason::EndTurn, origin: TurnOrigin::Interactive };
        let late = lease.finish(&event).await;
        assert_eq!(late.len(), 1);
        assert!(!kernel.turn_in_flight(context));
        assert!(wake_undelivered_input(kernel, kernel.blocks(), context, late).await.is_none());
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), requested.recv()).await.unwrap().unwrap();
        assert!(matches!(event.payload, TurnFlow::Requested { continuation_epoch: Some(e), .. } if e == epoch));
        completion_notice::deliver(kernel, &source, &stop).await.unwrap();
        assert!(requested.try_recv().is_none());
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}

#[cfg(test)]
mod usage_log_tests;

#[cfg(test)]
mod publish_tests;

/// Broker timeouts and interrupts use a paused clock for long-running calls.
#[cfg(test)]
mod tool_dispatch_timeout_tests;

/// Pending refusals retain the ask identity needed for result settlement.
#[cfg(test)]
mod ask_link_tests;

#[cfg(test)]
mod usage_tests;

#[cfg(test)]
mod error_child_anchor_tests;

#[cfg(test)]
mod authorship_tests;

#[cfg(test)]
mod gate_resume_cache_eviction_tests;

#[cfg(test)]
mod lifetime_tests;
