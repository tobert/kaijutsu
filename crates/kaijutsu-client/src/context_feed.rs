//! Client-side context change feed observer and [`ContextMirror`] state machine.
//!
//! [`context_feed_channel`] builds the Cap'n Proto observer; [`ContextMirror`]
//! maintains a consistent block list by reconciling versioned snapshots against
//! buffered and live deliveries.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use capnp::capability::Promise;
use kaijutsu_types::ContextId;
use kaijutsu_types::{
    BlockId, BlockMetadata, BlockSnapshot, OutputData, ProvenanceTag, Status, StyleSpan,
};
use tokio::sync::mpsc;

use crate::ui_capnp::{context_event, context_observer};
use kaijutsu_wire::{
    parse_block_id, parse_block_metadata, parse_block_snapshot, parse_output_data,
    parse_provenance, parse_style_spans,
};
use crate::subscriptions::SubscriptionEndReason;

// ============================================================================
// Typed deliveries
// ============================================================================

/// One accepted change to a context — a domain fact, already classified by the
/// kernel. Nothing here is an encoding a client has to interpret.
#[derive(Clone, Debug)]
pub enum ContextChange {
    /// A block was authored. `after_id` is the block it landed after; `None`
    /// means the beginning. The position is carried because a `BlockSnapshot`
    /// has no ordering key of its own.
    BlockInserted {
        block: Box<BlockSnapshot>,
        after_id: Option<BlockId>,
    },
    BlockDeleted {
        block_id: BlockId,
    },
    BlockMoved {
        block_id: BlockId,
        after_id: Option<BlockId>,
    },
    /// Text changed. Replace what you hold with `content`. (Streaming appends
    /// are pulled via `Kernel.readText` instead of riding this feed.)
    TextReplaced {
        block_id: BlockId,
        content: String,
    },
    StatusChanged {
        block_id: BlockId,
        status: Status,
    },
    CollapsedChanged {
        block_id: BlockId,
        collapsed: bool,
    },
    ExcludedChanged {
        block_id: BlockId,
        excluded: bool,
    },
    MetadataChanged {
        block_id: BlockId,
        metadata: Box<BlockMetadata>,
    },
    OutputChanged {
        block_id: BlockId,
        output: Option<Box<OutputData>>,
    },
    /// Styled spans / provenance tag changed after authoring; replaces the full span set.
    SpansChanged {
        block_id: BlockId,
        style_spans: Vec<StyleSpan>,
        provenance: Option<ProvenanceTag>,
    },
}

/// One change, with the context version it brought the context to.
///
/// The version is per event and not merely per delivery, because a batch can
/// straddle a client's snapshot: a burst of five mutations can be one delivery,
/// and `getBlocks` can be served in the middle of it. A per-delivery comparison
/// then has to take all five or none — taking all replays what the snapshot
/// already holds (a duplicated append), taking none loses the rest. Only the
/// event's own version answers the question.
#[derive(Clone, Debug)]
pub struct VersionedChange {
    pub version: u64,
    pub change: ContextChange,
}

/// One delivery: an ordered batch, and the version it brings the client to.
#[derive(Clone, Debug)]
pub struct ContextDelivery {
    pub context_id: ContextId,
    pub events: Vec<VersionedChange>,
    /// The version of the LAST event in `events`. Applying the batch in order
    /// makes the client's state exactly the context at this version — but see
    /// [`VersionedChange`] for why a client filters per event, not by this.
    pub version: u64,
}

impl ContextDelivery {
    /// The changes alone, in order, for a consumer that only reacts to what
    /// happened and lets [`ContextMirror`] handle versions.
    pub fn changes(&self) -> impl Iterator<Item = &ContextChange> {
        self.events.iter().map(|e| &e.change)
    }
}

/// What arrives on a feed.
#[derive(Clone, Debug)]
pub enum FeedEvent {
    Changed(ContextDelivery),
    /// The connection dropped and the actor has already re-subscribed. Nothing
    /// the kernel published during the outage is on this feed, so the mirror
    /// held before it is stale: call [`ContextMirror::begin_rehydrate`] on it
    /// and fetch a fresh snapshot with [`ContextMirror::apply_snapshot`].
    /// Continuing to apply deltas straight through without buffering would
    /// silently skip the gap; a delivery that lands mid-round must wait for
    /// the snapshot rather than land on the mirror the round is about to
    /// replace.
    Resubscribed,
    /// The feed ended and is **not** resumable: re-subscribe and refetch.
    /// `delivered_version` is the last version actually applied, useful for
    /// logging how far behind the client had fallen — never for patching
    /// forward.
    Terminated {
        reason: SubscriptionEndReason,
        delivered_version: u64,
    },
}

/// Cap'n Proto `ContextObserver::Server` forwarding deliveries into a bounded `mpsc` channel
/// (holding the RPC promise open on full channel so the kernel sees backpressure).
struct ContextObserverForwarder {
    event_tx: mpsc::Sender<FeedEvent>,
}

#[allow(refining_impl_trait)]
impl context_observer::Server for ContextObserverForwarder {
    fn on_context_changed(
        self: Rc<Self>,
        params: context_observer::OnContextChangedParams,
        _results: context_observer::OnContextChangedResults,
    ) -> Promise<(), capnp::Error> {
        let delivery = match parse_delivery(params) {
            Ok(d) => d,
            Err(e) => return Promise::err(e),
        };
        let tx = self.event_tx.clone();
        Promise::from_future(async move {
            tx.send(FeedEvent::Changed(delivery))
                .await
                .map_err(|_| capnp::Error::failed("context feed receiver dropped".into()))
        })
    }

    fn on_terminated(
        self: Rc<Self>,
        params: context_observer::OnTerminatedParams,
        _results: context_observer::OnTerminatedResults,
    ) -> Promise<(), capnp::Error> {
        let p = match params.get() {
            Ok(p) => p,
            Err(e) => return Promise::err(e),
        };
        let reason = match p.get_reason() {
            Ok(crate::ui_capnp::SubscriptionEndReason::SlowSubscriber) => {
                SubscriptionEndReason::SlowSubscriber
            }
            Ok(crate::ui_capnp::SubscriptionEndReason::ServerShutdown) => {
                SubscriptionEndReason::ServerShutdown
            }
            Ok(crate::ui_capnp::SubscriptionEndReason::Superseded) => {
                SubscriptionEndReason::Superseded
            }
            Ok(crate::ui_capnp::SubscriptionEndReason::InternalFault) => {
                SubscriptionEndReason::InternalFault
            }
            // An enumerant this build does not know. Honest beats guessed.
            Err(_) => SubscriptionEndReason::Unknown,
        };
        let delivered_version = p.get_delivered_version();
        let tx = self.event_tx.clone();
        Promise::from_future(async move {
            // A dropped receiver here is not an error worth failing the call
            // for: the feed is over either way.
            let _ = tx
                .send(FeedEvent::Terminated {
                    reason,
                    delivered_version,
                })
                .await;
            Ok(())
        })
    }
}

/// Build a `ContextObserver` callback client plus the receiver its deliveries
/// land on. Pass the client to `subscribe_context`; drain the receiver.
pub fn context_feed_channel(
    capacity: usize,
) -> (context_observer::Client, mpsc::Receiver<FeedEvent>) {
    let (tx, rx) = mpsc::channel(capacity);
    let client: context_observer::Client =
        capnp_rpc::new_client(ContextObserverForwarder { event_tx: tx });
    (client, rx)
}

fn parse_delivery(
    params: context_observer::OnContextChangedParams,
) -> Result<ContextDelivery, capnp::Error> {
    let p = params.get()?;
    let context_id = ContextId::try_from_slice(p.get_context_id()?).ok_or_else(|| {
        capnp::Error::failed("invalid context ID on a context feed delivery".into())
    })?;
    let version = p.get_version();
    let list = p.get_events()?;
    let mut events = Vec::with_capacity(list.len() as usize);
    for reader in list.iter() {
        events.push(VersionedChange {
            version: reader.get_version(),
            change: parse_change(reader)?,
        });
    }
    Ok(ContextDelivery {
        context_id,
        events,
        version,
    })
}

fn parse_change(reader: context_event::Reader<'_>) -> Result<ContextChange, capnp::Error> {
    Ok(match reader.which()? {
        context_event::BlockInserted(r) => {
            let r = r?;
            let block = parse_block_snapshot(&r.get_block()?)?;
            let after_id = if r.get_has_after_id() {
                Some(parse_block_id(&r.get_after_id()?)?)
            } else {
                None
            };
            ContextChange::BlockInserted {
                block: Box::new(block),
                after_id,
            }
        }
        context_event::BlockDeleted(r) => ContextChange::BlockDeleted {
            block_id: parse_block_id(&r?)?,
        },
        context_event::BlockMoved(r) => {
            let r = r?;
            ContextChange::BlockMoved {
                block_id: parse_block_id(&r.get_block_id()?)?,
                after_id: if r.get_has_after_id() {
                    Some(parse_block_id(&r.get_after_id()?)?)
                } else {
                    None
                },
            }
        }
        context_event::TextReplaced(r) => {
            let r = r?;
            ContextChange::TextReplaced {
                block_id: parse_block_id(&r.get_block_id()?)?,
                content: r.get_content()?.to_str()?.to_owned(),
            }
        }
        context_event::StatusChanged(r) => {
            let r = r?;
            ContextChange::StatusChanged {
                block_id: parse_block_id(&r.get_block_id()?)?,
                status: r.get_status()?.into(),
            }
        }
        context_event::CollapsedChanged(r) => {
            let r = r?;
            ContextChange::CollapsedChanged {
                block_id: parse_block_id(&r.get_block_id()?)?,
                collapsed: r.get_value(),
            }
        }
        context_event::ExcludedChanged(r) => {
            let r = r?;
            ContextChange::ExcludedChanged {
                block_id: parse_block_id(&r.get_block_id()?)?,
                excluded: r.get_value(),
            }
        }
        context_event::MetadataChanged(r) => {
            let r = r?;
            let block_id = parse_block_id(&r.get_block_id()?)?;
            ContextChange::MetadataChanged {
                block_id,
                metadata: Box::new(parse_block_metadata(&block_id, r.get_metadata()?)?),
            }
        }
        context_event::OutputChanged(r) => {
            let r = r?;
            ContextChange::OutputChanged {
                block_id: parse_block_id(&r.get_block_id()?)?,
                output: if r.has_output() { Some(Box::new(parse_output_data(r.get_output()?)?)) } else { None },
            }
        }
        context_event::SpansChanged(r) => {
            let r = r?;
            ContextChange::SpansChanged {
                block_id: parse_block_id(&r.get_block_id()?)?,
                style_spans: parse_style_spans(r.get_style_spans()?),
                provenance: parse_provenance(
                    r.get_provenance_transform()?.to_str()?,
                    r.get_provenance_version(),
                ),
            }
        }
    })
}

/// Source of block revisions. Process-wide, so a cache keyed by a revision
/// stays correct when one mirror of a context replaces another.
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_revision() -> u64 {
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

// ============================================================================
// The mirror — one tested implementation of the client rules
// ============================================================================

/// Why a delivery could not be applied.
#[derive(Debug, PartialEq, Eq)]
pub enum MirrorError {
    /// A delivery arrived for a context this mirror does not follow. Applying
    /// it would mix two version counters into one, so it is refused rather
    /// than ignored.
    WrongContext {
        expected: ContextId,
        got: ContextId,
    },
    /// A change named a block the mirror does not hold. The mirror is stale or
    /// a delivery was lost — either way the honest repair is a fresh snapshot,
    /// not a guess.
    UnknownBlock(BlockId),
    /// A delivery arrived at or below the version already applied. The caller
    /// should re-subscribe and refetch: version going backwards means this
    /// mirror is not following one ordered feed.
    VersionWentBackwards { have: u64, got: u64 },
    /// An earlier delivery failed partway through, so these blocks are a
    /// half-applied batch. The mirror refuses everything until a fresh
    /// snapshot replaces them.
    NeedsRehydration,
    /// Deliveries piled up waiting for a snapshot that never landed. The
    /// buffer was dropped; the mirror needs a fresh snapshot, which covers
    /// everything the dropped deliveries held.
    BufferOverflow { cap: usize },
}

impl std::fmt::Display for MirrorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongContext { expected, got } => {
                write!(f, "delivery for {got} on a mirror following {expected}")
            }
            Self::UnknownBlock(id) => write!(f, "change for a block the mirror has never seen: {id}"),
            Self::VersionWentBackwards { have, got } => {
                write!(f, "delivery at version {got} after {have} was applied")
            }
            Self::NeedsRehydration => write!(
                f,
                "mirror holds a half-applied delivery and needs a fresh snapshot"
            ),
            Self::BufferOverflow { cap } => write!(
                f,
                "more than {cap} deliveries buffered without a snapshot; buffer dropped"
            ),
        }
    }
}

impl std::error::Error for MirrorError {}

/// Failure while subscribing to a context's change feed and hydrating its
/// initial snapshot via [`crate::ActorHandle::hydrate_context`].
#[derive(Debug, thiserror::Error)]
pub enum HydrateError {
    #[error("subscribe context feed: {0}")]
    Subscribe(#[source] crate::CallError),
    #[error("fetch context snapshot: {0}")]
    Snapshot(#[source] crate::CallError),
    #[error("apply context snapshot: {0}")]
    Mirror(#[from] MirrorError),
}

/// How many deliveries a mirror holds while it waits for a snapshot. A
/// snapshot that is still missing after this many deliveries is not coming
/// soon; the mirror drops the buffer and reports [`MirrorError::BufferOverflow`]
/// so the caller fetches a new one.
pub const MAX_BUFFERED_DELIVERIES: usize = 4096;

/// A client's view of one context, maintained from the change feed.
///
/// # The recovery dance, and why its order is not negotiable
///
/// ```text
/// subscribe  ->  buffer whatever arrives
///            ->  getBlocks (blocks AND the version they were read at)
///            ->  apply_snapshot(blocks, version)
///            ->  apply() each later delivery
/// ```
///
/// Fetching before subscribing loses any change that lands in the gap.
/// Applying a delivery before the snapshot corrupts the text it describes. The
/// version resolves the overlap: anything at or below the snapshot's version is
/// already in the snapshot and is dropped, and applying it twice — an append
/// especially — is corruption, not a no-op.
#[derive(Debug)]
pub struct ContextMirror {
    context_id: ContextId,
    /// Blocks in document order.
    blocks: Vec<BlockSnapshot>,
    /// `block_id` -> index into `blocks`, rebuilt on any positional change.
    index: HashMap<BlockId, usize>,
    /// `block_id` -> the revision of the block as it now stands.
    revisions: HashMap<BlockId, u64>,
    version: u64,
    /// The version the snapshot was read at. Everything at or below it is
    /// provably already in `blocks`, so a delivery that old is a duplicate to
    /// discard rather than a fault to report — see `receive`.
    snapshot_version: u64,
    /// Deliveries received before the snapshot arrived.
    buffered: Vec<ContextDelivery>,
    snapshot_applied: bool,
    /// Set when a delivery failed partway through, leaving the blocks in a
    /// state no caller can reason about. Cleared only by a fresh snapshot.
    poisoned: bool,
}

impl ContextMirror {
    /// A mirror with no snapshot yet. Deliveries are buffered until
    /// [`Self::apply_snapshot`] is called.
    pub fn new(context_id: ContextId) -> Self {
        Self {
            context_id,
            blocks: Vec::new(),
            index: HashMap::new(),
            revisions: HashMap::new(),
            version: 0,
            snapshot_version: 0,
            buffered: Vec::new(),
            snapshot_applied: false,
            poisoned: false,
        }
    }

    pub fn context_id(&self) -> ContextId {
        self.context_id
    }

    /// The version this mirror's state corresponds to.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Blocks in document order.
    pub fn blocks(&self) -> &[BlockSnapshot] {
        &self.blocks
    }

    pub fn block(&self, id: &BlockId) -> Option<&BlockSnapshot> {
        self.index.get(id).map(|i| &self.blocks[*i])
    }

    /// A number that moves each time this block's content or state does, for
    /// a client that caches what it drew. It means nothing beyond "changed or
    /// not": a fresh snapshot moves every block, and no two mirrors share one.
    /// `0` for a block this mirror does not hold.
    pub fn revision(&self, id: &BlockId) -> u64 {
        self.revisions.get(id).copied().unwrap_or(0)
    }

    /// Has a snapshot been applied? Until it has, everything is buffered.
    pub fn is_hydrated(&self) -> bool {
        self.snapshot_applied
    }

    /// Start a rehydrate on this same mirror after a reconnect
    /// (`FeedEvent::Resubscribed`): [`Self::receive`] buffers again exactly
    /// as it does before the first snapshot, so a delivery that lands while
    /// the round is in flight waits for the snapshot that follows instead of
    /// landing on a mirror the round is about to discard. `blocks` and
    /// `version` are left alone, so a caller that keeps rendering this
    /// mirror mid-round shows the last good state rather than nothing.
    ///
    /// Does not un-poison — a poisoned mirror stays poisoned until
    /// [`Self::apply_snapshot`] clears it, the same as any other rehydrate —
    /// but it buffers meanwhile, poisoned or not, since the snapshot on its
    /// way is the repair.
    pub fn begin_rehydrate(&mut self) {
        self.snapshot_applied = false;
    }

    /// Buffer up to [`MAX_BUFFERED_DELIVERIES`] before a snapshot, then apply
    /// deliveries in order. Events already covered by the snapshot are skipped.
    pub fn receive(&mut self, delivery: ContextDelivery) -> Result<(), MirrorError> {
        if delivery.context_id != self.context_id {
            return Err(MirrorError::WrongContext {
                expected: self.context_id,
                got: delivery.context_id,
            });
        }
        // Buffering comes before the poison check: a mirror mid-rehydrate
        // is about to receive the snapshot that clears its poison, and the
        // deliveries it buffers meanwhile drain after that.
        if !self.snapshot_applied {
            if self.buffered.len() >= MAX_BUFFERED_DELIVERIES {
                self.buffered.clear();
                return Err(MirrorError::BufferOverflow {
                    cap: MAX_BUFFERED_DELIVERIES,
                });
            }
            self.buffered.push(delivery);
            return Ok(());
        }
        if self.poisoned {
            return Err(MirrorError::NeedsRehydration);
        }
        self.apply(delivery)
    }

    /// Install a snapshot fetched with `getBlocks`, then drain whatever was
    /// buffered while it was in flight.
    ///
    /// Buffered deliveries at or below `version` are dropped — the snapshot
    /// already contains them.
    pub fn apply_snapshot(
        &mut self,
        blocks: Vec<BlockSnapshot>,
        version: u64,
    ) -> Result<(), MirrorError> {
        self.blocks = blocks;
        self.reindex();
        self.revisions = self.blocks.iter().map(|b| (b.id, next_revision())).collect();
        self.version = version;
        self.snapshot_version = version;
        self.snapshot_applied = true;
        // A fresh snapshot is exactly the repair a poisoned mirror needed.
        self.poisoned = false;

        let mut buffered = std::mem::take(&mut self.buffered);
        buffered.sort_by_key(|d| d.version);
        for delivery in buffered {
            // No per-delivery filter here: `apply` drops the events the
            // snapshot already holds and keeps the rest, which is the only
            // correct answer for a batch that straddles `version`.
            self.apply(delivery)?;
        }
        Ok(())
    }

    /// Apply one delivery event-by-event (batches can straddle the snapshot version).
    /// Any error poisons the mirror until [`Self::apply_snapshot`] installs fresh state.
    fn apply(&mut self, delivery: ContextDelivery) -> Result<(), MirrorError> {
        let before_delivery = self.version;
        for event in delivery.events {
            if event.version <= self.snapshot_version {
                // Already in the snapshot this mirror was hydrated from.
                continue;
            }
            // One mutation can project several events at the same version.
            // They must arrive together, above the previous delivery's version;
            // versions from an earlier delivery are still refused.
            if event.version <= before_delivery || event.version < self.version {
                return self.poison(MirrorError::VersionWentBackwards {
                    have: self.version,
                    got: event.version,
                });
            }
            if let Err(e) = self.apply_change(event.change) {
                return self.poison(e);
            }
            // Advanced per event, so a failure later in the batch leaves the
            // version pointing at the last change that actually landed.
            self.version = event.version;
        }
        Ok(())
    }

    /// Mark the mirror unusable and return the error that caused it.
    fn poison(&mut self, error: MirrorError) -> Result<(), MirrorError> {
        self.poisoned = true;
        Err(error)
    }

    /// Apply a `readText` streaming slice without changing `self.version()`.
    /// Returns `true` when applied cleanly, or `false` when an append slice's
    /// character offset does not match the mirror's current block length (the
    /// caller should reset that block's `(gen, have)` to `0` and re-fetch).
    pub fn apply_text_slice(&mut self, slice: &kaijutsu_types::TextReadSlice) -> bool {
        if slice.missing {
            return true;
        }
        let Some(&idx) = self.index.get(&slice.block_id) else {
            return true;
        };
        if slice.is_append {
            let have = self.blocks[idx].content.chars().count() as u64;
            if slice.offset != have {
                return false;
            }
            if !slice.text.is_empty() {
                self.blocks[idx].content.push_str(&slice.text);
                self.revisions.insert(slice.block_id, next_revision());
            }
        } else {
            self.blocks[idx].content.clear();
            self.blocks[idx].content.push_str(&slice.text);
            self.revisions.insert(slice.block_id, next_revision());
        }
        if slice.finished && !self.blocks[idx].status.is_terminal() {
            self.blocks[idx].status = Status::Done;
            self.revisions.insert(slice.block_id, next_revision());
        }
        true
    }
}

/// Client-side cursor table for pull-based `readText` streaming (`docs/storage.md`,
/// Step 6). Tracks each open model block's `(gen, have)` Unicode scalar offset
/// and applies returned slices without touching `ContextMirror::version()`.
#[derive(Debug, Default, Clone)]
pub struct TextPollState {
    cursors: HashMap<BlockId, (u64, u64)>,
}

impl TextPollState {
    /// Build `readText` requests for every open (`Running`/`Waiting`) model
    /// block in `mirror`, PLUS any block that still holds an active cursor
    /// (so a `StatusChanged(Done)` arriving ahead of the final poll cannot drop
    /// the last streamed tail before the server confirms `finished`/`missing`).
    pub fn requests_for(&self, mirror: &ContextMirror) -> Vec<kaijutsu_types::TextReadRequest> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for b in mirror.blocks() {
            let is_open = b.role == kaijutsu_types::Role::Model
                && matches!(b.status, Status::Running | Status::Waiting);
            if is_open || self.cursors.contains_key(&b.id) {
                let (generation, have) = self.cursors.get(&b.id).copied().unwrap_or((0, 0));
                seen.insert(b.id);
                out.push(kaijutsu_types::TextReadRequest {
                    block_id: b.id,
                    generation,
                    have,
                });
            }
        }
        // Keep requesting tracked cursors even if not yet visible in mirror so
        // a `missing` response clears them cleanly instead of leaking.
        for (&block_id, &(generation, have)) in &self.cursors {
            if seen.insert(block_id) {
                out.push(kaijutsu_types::TextReadRequest {
                    block_id,
                    generation,
                    have,
                });
            }
        }
        out
    }

    /// Apply a `TextReadResponse` to `mirror`. Returns `(changed_blocks, needs_refetch)`.
    /// When an append slice's offset mismatches the mirror's char length, resets
    /// that block's cursor to `(0, 0)` and sets `needs_refetch = true`.
    pub fn apply_response(
        &mut self,
        mirror: &mut ContextMirror,
        response: &kaijutsu_types::TextReadResponse,
    ) -> (Vec<BlockId>, bool) {
        let mut changed = Vec::new();
        let mut needs_refetch = false;
        for slice in &response.slices {
            if slice.missing {
                self.cursors.remove(&slice.block_id);
                continue;
            }
            if !mirror.apply_text_slice(slice) {
                self.cursors.remove(&slice.block_id);
                needs_refetch = true;
                continue;
            }
            if slice.finished {
                self.cursors.remove(&slice.block_id);
            } else {
                self.cursors.insert(slice.block_id, (slice.generation, slice.len));
            }
            if !slice.text.is_empty() || !slice.is_append || slice.finished {
                changed.push(slice.block_id);
            }
        }
        (changed, needs_refetch)
    }

    /// Drop cursor state for a deleted block.
    pub fn note_block_deleted(&mut self, block_id: &BlockId) {
        self.cursors.remove(block_id);
    }

    /// Drop cursor state when a full `TextReplaced` arrives so finalized blocks
    /// do not trigger a redundant post-`TextReplaced` `readText` refetch.
    pub fn note_text_replaced(&mut self, block_id: &BlockId) {
        self.cursors.remove(block_id);
    }

    /// Pre-arm a `(0, 0)` cursor when an open (`Running`/`Waiting`) model block
    /// is inserted so streaming deltas are polled immediately.
    pub fn note_block_inserted(&mut self, block: &BlockSnapshot) {
        if block.role == kaijutsu_types::Role::Model
            && matches!(block.status, Status::Running | Status::Waiting)
        {
            self.cursors.entry(block.id).or_insert((0, 0));
        }
    }

    /// Clear all cursors (e.g., on rehydrate or context release).
    pub fn clear(&mut self) {
        self.cursors.clear();
    }
}

impl ContextMirror {

    fn apply_change(&mut self, change: ContextChange) -> Result<(), MirrorError> {
        // The block whose drawn form this change moves. A move changes order
        // only, and a delete leaves nothing to draw.
        let touched = match &change {
            ContextChange::BlockInserted { block, .. } => Some(block.id),
            ContextChange::BlockDeleted { block_id } => {
                self.revisions.remove(block_id);
                None
            }
            ContextChange::BlockMoved { .. } => None,
            ContextChange::TextReplaced { block_id, .. }
            | ContextChange::StatusChanged { block_id, .. }
            | ContextChange::CollapsedChanged { block_id, .. }
            | ContextChange::ExcludedChanged { block_id, .. }
            | ContextChange::MetadataChanged { block_id, .. }
            | ContextChange::OutputChanged { block_id, .. }
            | ContextChange::SpansChanged { block_id, .. } => Some(*block_id),
        };
        match change {
            ContextChange::BlockInserted { block, after_id } => {
                let at = self.position_after(after_id.as_ref())?;
                self.blocks.insert(at, *block);
                self.reindex();
            }
            ContextChange::BlockDeleted { block_id } => {
                let i = self.require(&block_id)?;
                self.blocks.remove(i);
                self.reindex();
            }
            ContextChange::BlockMoved { block_id, after_id } => {
                let from = self.require(&block_id)?;
                let block = self.blocks.remove(from);
                // Reindex BEFORE resolving the anchor: every block after the
                // one just removed shifted down, and an anchor resolved against
                // the stale index lands the block one slot too far right — off
                // the end of the vector when the anchor was last.
                self.reindex();
                let at = self.position_after(after_id.as_ref())?;
                self.blocks.insert(at, block);
                self.reindex();
            }
            ContextChange::TextReplaced { block_id, content } => {
                let i = self.require(&block_id)?;
                self.blocks[i].content = content;
            }
            ContextChange::StatusChanged { block_id, status } => {
                let i = self.require(&block_id)?;
                self.blocks[i].status = status;
            }
            ContextChange::CollapsedChanged {
                block_id,
                collapsed,
            } => {
                let i = self.require(&block_id)?;
                self.blocks[i].collapsed = collapsed;
            }
            ContextChange::ExcludedChanged { block_id, excluded } => {
                let i = self.require(&block_id)?;
                self.blocks[i].excluded = excluded;
            }
            ContextChange::MetadataChanged { block_id, metadata } => {
                let i = self.require(&block_id)?;
                self.blocks[i].apply_metadata(&metadata);
            }
            ContextChange::OutputChanged { block_id, output } => {
                let i = self.require(&block_id)?;
                self.blocks[i].output = output.map(|o| *o);
            }
            ContextChange::SpansChanged {
                block_id,
                style_spans,
                provenance,
            } => {
                let i = self.require(&block_id)?;
                // Whole-projection replace, both fields together: a
                // reprojection that clears styling must clear it here too,
                // and a tag that outlived its spans would claim an original
                // the spans no longer describe.
                self.blocks[i].style_spans = style_spans;
                self.blocks[i].provenance = provenance;
            }
        }
        // Only after the change landed: an unknown block returned above.
        if let Some(id) = touched {
            self.revisions.insert(id, next_revision());
        }
        Ok(())
    }

    fn require(&self, id: &BlockId) -> Result<usize, MirrorError> {
        self.index
            .get(id)
            .copied()
            .ok_or(MirrorError::UnknownBlock(*id))
    }

    /// Anchor index after `after_id` (`None` = start; unknown anchor is an error).
    fn position_after(&self, after_id: Option<&BlockId>) -> Result<usize, MirrorError> {
        match after_id {
            None => Ok(0),
            Some(id) => self.require(id).map(|i| i + 1),
        }
    }

    fn reindex(&mut self) {
        self.index.clear();
        for (i, block) in self.blocks.iter().enumerate() {
            self.index.insert(block.id, i);
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockKind, PrincipalId, Role};

    fn ctx() -> ContextId {
        ContextId::new()
    }

    #[test]
    fn output_presence_survives_context_change_decoding() {
        let context = ctx();
        let mut initial = block(context, 1, "plain stdout");
        initial.output = Some(OutputData::text("previous structured output"));
        for (present, rich) in [(false, None), (true, None), (true, Some("{\"beat\":1}"))] {
            let mut message = capnp::message::Builder::new_default();
            let mut change = message.init_root::<context_event::Builder>().init_output_changed();
            {
                let mut id = change.reborrow().init_block_id();
                id.set_context_id(context.as_bytes());
                id.set_principal_id(initial.id.principal_id.as_bytes());
                id.set_seq(initial.id.seq);
            }
            if present {
                let mut output = change.init_output();
                if let Some(json) = rich { output.set_rich_json(json); }
            }
            let change = parse_change(message.get_root_as_reader::<context_event::Reader>().unwrap()).unwrap();
            let mut mirror = ContextMirror::new(context);
            mirror.apply_snapshot(vec![initial.clone()], 0).unwrap();
            mirror.receive(delivery(context, 1, vec![change])).unwrap();
            let seen = &mirror.blocks()[0];
            assert_eq!(seen.output.is_some(), present, "absent output clears; present empty output remains present");
            assert_eq!(seen.content, "plain stdout");
            if let Some(output) = &seen.output {
                assert_eq!(output.rich_json, rich.map(|json| serde_json::from_str(json).unwrap()));
            }
        }
    }

    #[test]
    fn a_corrupt_stderr_on_a_metadata_change_fails_the_delivery() {
        let mut message = capnp::message::Builder::new_default();
        let mut change = message.init_root::<context_event::Builder>().init_metadata_changed();
        {
            let mut id = change.reborrow().init_block_id();
            id.set_context_id(ctx().as_bytes());
            id.set_principal_id(PrincipalId::new().as_bytes());
            id.set_seq(1);
        }
        let mut metadata = change.init_metadata();
        metadata.set_has_stderr(true);
        metadata.set_stderr(capnp::text::Reader(&[0xff, 0xfe]));
        let parsed = parse_change(message.get_root_as_reader::<context_event::Reader>().unwrap());
        let error = parsed.expect_err("a corrupt stderr was read as no stderr");
        assert!(error.to_string().contains("stderr"), "{error}");
    }

    #[test]
    fn a_mirror_without_a_snapshot_stops_buffering_at_the_cap() {
        let context = ctx();
        let mut mirror = ContextMirror::new(context);
        let text = || ContextChange::TextReplaced { block_id: BlockId::new(context, PrincipalId::new(), 1), content: "x".into() };
        for version in 1..=MAX_BUFFERED_DELIVERIES as u64 {
            mirror.receive(delivery(context, version, vec![text()])).unwrap();
        }
        assert_eq!(
            mirror.receive(delivery(context, MAX_BUFFERED_DELIVERIES as u64 + 1, vec![text()])),
            Err(MirrorError::BufferOverflow { cap: MAX_BUFFERED_DELIVERIES })
        );
        assert!(mirror.buffered.is_empty(), "the overflowing buffer is dropped, not kept growing");
        assert!(mirror.receive(delivery(context, 1, vec![text()])).is_ok(), "buffering resumes for the next snapshot round");
        assert_eq!(mirror.buffered.len(), 1);
    }

    fn block(context_id: ContextId, seq: u64, content: &str) -> BlockSnapshot {
        let id = BlockId::new(context_id, PrincipalId::new(), seq);
        let mut snap = BlockSnapshot::text(id, None, Role::User, content);
        snap.kind = BlockKind::Text;
        snap
    }

    /// A delivery whose events all landed at `version` — the common shape,
    /// where one delivery carries one mutation's worth of changes.
    fn delivery(
        context_id: ContextId,
        version: u64,
        events: Vec<ContextChange>,
    ) -> ContextDelivery {
        ContextDelivery {
            context_id,
            events: events
                .into_iter()
                .map(|change| VersionedChange { version, change })
                .collect(),
            version,
        }
    }

    /// A delivery that batches SEVERAL mutations — the shape that straddles a
    /// snapshot, and the one a per-delivery version cannot describe.
    fn batched(context_id: ContextId, events: Vec<(u64, ContextChange)>) -> ContextDelivery {
        let version = events.last().map(|(v, _)| *v).unwrap_or(0);
        ContextDelivery {
            context_id,
            events: events
                .into_iter()
                .map(|(version, change)| VersionedChange { version, change })
                .collect(),
            version,
        }
    }

    #[test]
    fn one_mutation_can_have_multiple_events_but_cannot_be_delivered_twice() {
        let c = ctx();
        let b = block(c, 1, "start");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 1).unwrap();
        let group = delivery(c, 2, vec![
            ContextChange::TextReplaced { block_id: id, content: "start!".into() },
            ContextChange::StatusChanged { block_id: id, status: Status::Done },
        ]);
        mirror.receive(group.clone()).unwrap();
        assert_eq!(mirror.block(&id).unwrap().content, "start!");
        assert_eq!(mirror.version(), 2);
        assert_eq!(mirror.receive(group), Err(MirrorError::VersionWentBackwards { have: 2, got: 2 }));
        assert_eq!(mirror.block(&id).unwrap().content, "start!");
    }

    #[test]
    fn snapshot_overlap_discards_the_whole_accepted_group() {
        let c = ctx();
        let b = block(c, 1, "start!");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.receive(batched(c, vec![
            (2, ContextChange::TextReplaced { block_id: id, content: "start!".into() }),
            (2, ContextChange::StatusChanged { block_id: id, status: Status::Done }),
            (3, ContextChange::TextReplaced { block_id: id, content: "start!next".into() }),
        ])).unwrap();
        mirror.apply_snapshot(vec![b], 2).unwrap();
        assert_eq!(mirror.block(&id).unwrap().content, "start!next");
        assert_eq!(mirror.version(), 3);
    }

    /// The whole point of the feed: a client that only appends suffixes and
    /// swaps in replacements ends up with the kernel's text.
    #[test]
    fn applying_a_delivery_reproduces_the_text() {
        let c = ctx();
        let b = block(c, 1, "");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 10).unwrap();

        // These two appends are separate mutations, so they have two versions.
        mirror
            .receive(batched(
                c,
                vec![
                    (
                        11,
                        ContextChange::TextReplaced { block_id: id, content: "こんにちは".into(),
                        },
                    ),
                    (
                        12,
                        ContextChange::TextReplaced { block_id: id, content: "、世界".into(),
                        },
                    ),
                ],
            ))
            .unwrap();
        mirror
            .receive(delivery(
                c,
                13,
                vec![ContextChange::TextReplaced {
                    block_id: id,
                    content: "はい、世界".into(),
                }],
            ))
            .unwrap();

        assert_eq!(mirror.block(&id).unwrap().content, "はい、世界");
        assert_eq!(mirror.version(), 13);
    }

    /// A `Resubscribed` reconnect keeps the same mirror rather than
    /// replacing it, so it needs the same protection a brand-new mirror
    /// already has: `begin_rehydrate` reopens the buffer, a delivery that
    /// lands mid-round waits in it instead of applying to state the round is
    /// about to discard, and the snapshot that follows filters it exactly
    /// like the very first hydrate does — dropping what it already covers,
    /// keeping what it does not.
    /// A poisoned mirror is exactly the one a rehydrate repairs, so a
    /// delivery that lands during its round is buffered like any other and
    /// drained by the snapshot that clears the poison, not refused.
    #[test]
    fn a_poisoned_mirror_still_buffers_during_a_rehydrate() {
        let c = ctx();
        let a = block(c, 1, "a");
        let b = block(c, 2, "b");
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![a.clone()], 5).unwrap();
        let six = delivery(c, 6, vec![ContextChange::BlockInserted { block: Box::new(b.clone()), after_id: Some(a.id) }]);
        mirror.receive(six.clone()).unwrap();
        // The same version twice is a duplicate, which poisons.
        assert!(mirror.receive(six).is_err());

        mirror.begin_rehydrate();
        let x = block(c, 3, "x");
        mirror
            .receive(delivery(c, 8, vec![ContextChange::BlockInserted { block: Box::new(x.clone()), after_id: Some(b.id) }]))
            .expect("a rehydrating mirror buffers, poisoned or not");

        mirror.apply_snapshot(vec![a.clone(), b.clone()], 7).unwrap();
        let ids: Vec<_> = mirror.blocks().iter().map(|blk| blk.id).collect();
        assert_eq!(ids, vec![a.id, b.id, x.id], "the buffered delivery drained after the snapshot cleared the poison");
    }

   #[test]
    fn a_rehydrate_buffers_a_delivery_and_filters_it_against_the_new_snapshot() {
        let c = ctx();
        let a = block(c, 1, "a");
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![a.clone()], 5).unwrap();

        mirror.begin_rehydrate();
        assert!(!mirror.is_hydrated(), "buffering again, like a mirror with no snapshot yet");

        let b = block(c, 2, "b");
        let x = block(c, 3, "x");
        // One delivery straddling the snapshot version to come: version 6 is
        // already in the version-7 snapshot below, version 8 is not.
        mirror
            .receive(batched(
                c,
                vec![
                    (
                        6,
                        ContextChange::BlockInserted { block: Box::new(b.clone()), after_id: Some(a.id) },
                    ),
                    (
                        8,
                        ContextChange::BlockInserted { block: Box::new(x.clone()), after_id: Some(b.id) },
                    ),
                ],
            ))
            .unwrap();
        assert!(!mirror.is_hydrated(), "still buffering — no snapshot has landed yet");

        // The kernel's own state at version 7 already reflects the
        // version-6 insert.
        mirror.apply_snapshot(vec![a.clone(), b.clone()], 7).unwrap();

        let ids: Vec<_> = mirror.blocks().iter().map(|blk| blk.id).collect();
        assert_eq!(
            ids,
            vec![a.id, b.id, x.id],
            "x from version 8 landed once; b from version 6 was not duplicated"
        );
        assert_eq!(mirror.version(), 8);
    }

    #[test]
    fn spans_changed_replaces_the_whole_projection() {
        let c = ctx();
        let b = block(c, 1, "hello world");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 10).unwrap();
        assert!(mirror.block(&id).unwrap().style_spans.is_empty());

        let spans = vec![StyleSpan {
            start: 0,
            end: 5,
            fg: Some(kaijutsu_types::StyleColor::Indexed(2)),
            bg: None,
            attrs: kaijutsu_types::StyleAttrs::BOLD,
        }];
        mirror
            .receive(delivery(
                c,
                11,
                vec![ContextChange::SpansChanged {
                    block_id: id,
                    style_spans: spans.clone(),
                    provenance: Some(ProvenanceTag {
                        transform: "ansi-strip".into(),
                        version: 1,
                    }),
                }],
            ))
            .unwrap();
        let held = mirror.block(&id).unwrap();
        assert_eq!(held.style_spans, spans);
        assert_eq!(held.provenance.as_ref().map(|p| p.transform.as_str()), Some("ansi-strip"));

        // A reprojection that yields nothing clears both fields.
        mirror
            .receive(delivery(
                c,
                12,
                vec![ContextChange::SpansChanged {
                    block_id: id,
                    style_spans: Vec::new(),
                    provenance: None,
                }],
            ))
            .unwrap();
        let held = mirror.block(&id).unwrap();
        assert!(held.style_spans.is_empty(), "an empty projection must clear the spans");
        assert_eq!(held.provenance, None, "the tag never outlives the spans it describes");
        // Styling never touches the text.
        assert_eq!(held.content, "hello world");
    }

    /// A block the mirror does not hold is a lost delivery, not something to
    /// absorb — spans follow the same rule as every other block-addressed
    /// change.
    #[test]
    fn spans_changed_for_an_unknown_block_is_an_error() {
        let c = ctx();
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![], 10).unwrap();
        let stranger = BlockId::new(c, PrincipalId::new(), 99);
        let err = mirror
            .receive(delivery(
                c,
                11,
                vec![ContextChange::SpansChanged {
                    block_id: stranger,
                    style_spans: Vec::new(),
                    provenance: None,
                }],
            ))
            .unwrap_err();
        assert_eq!(err, MirrorError::UnknownBlock(stranger));
    }

    /// Buffered deliveries at or below the snapshot version are discarded.
    #[test]
    fn buffered_deliveries_at_or_below_the_snapshot_are_discarded() {
        let c = ctx();
        let b = block(c, 1, "abc");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);

        // Arrived while getBlocks was in flight, in the wrong order, and one of
        // them is already included in the snapshot we are about to apply.
        mirror
            .receive(delivery(
                c,
                6,
                vec![ContextChange::TextReplaced { block_id: id, content: "abce".into(),
                }],
            ))
            .unwrap();
        mirror
            .receive(delivery(
                c,
                5,
                vec![ContextChange::TextReplaced { block_id: id, content: "abcd".into(),
                }],
            ))
            .unwrap();
        assert!(!mirror.is_hydrated());

        // The snapshot already contains everything through version 5.
        mirror.apply_snapshot(vec![b], 5).unwrap();

        assert_eq!(
            mirror.block(&id).unwrap().content,
            "abce",
            "the version-5 append is already in the snapshot and must not be replayed"
        );
        assert_eq!(mirror.version(), 6);
    }

    /// The straggler case: a delivery that raced the snapshot fetch and lost.
    ///
    /// A client is allowed to fetch first and drain after — it should not have
    /// to race `getBlocks` against its receiver to avoid a spurious error. The
    /// snapshot was read AT a version, so anything at or below it is provably
    /// already applied, and the only correct thing to do is drop it.
    #[test]
    fn a_delivery_the_snapshot_already_includes_is_discarded_not_refused() {
        let c = ctx();
        let b = block(c, 1, "abc");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 5).unwrap();

        // Arrived late, on the wire, after the snapshot was installed.
        mirror
            .receive(delivery(
                c,
                5,
                vec![ContextChange::TextReplaced { block_id: id, content: "c".into(),
                }],
            ))
            .expect("a straggler the snapshot covers is not an error");
        mirror
            .receive(delivery(
                c,
                3,
                vec![ContextChange::TextReplaced { block_id: id, content: "b".into(),
                }],
            ))
            .expect("an older straggler likewise");

        assert_eq!(
            mirror.block(&id).unwrap().content,
            "abc",
            "neither straggler may be applied — that would double the text"
        );
        assert_eq!(mirror.version(), 5);
    }

    /// The distinction that makes the discard above safe: once the mirror has
    /// advanced PAST the snapshot under its own steam, a delivery that fails to
    /// advance is an inversion — a change that arrived after a later one and
    /// was never applied. Applying it is out of order and dropping it loses a
    /// change, so it must be refused.
    #[test]
    fn an_inversion_above_the_snapshot_is_still_refused() {
        let c = ctx();
        let b = block(c, 1, "abc");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 5).unwrap();

        mirror
            .receive(delivery(
                c,
                7,
                vec![ContextChange::TextReplaced { block_id: id, content: "abcd".into(),
                }],
            ))
            .unwrap();

        // Version 6 never arrived before 7 did. It is not in the snapshot
        // (which stopped at 5) and it was not applied, so this mirror is
        // missing a change no matter what it does with this delivery.
        let err = mirror
            .receive(delivery(
                c,
                6,
                vec![ContextChange::TextReplaced { block_id: id, content: "MISSING".into(),
                }],
            ))
            .unwrap_err();
        assert_eq!(
            err,
            MirrorError::VersionWentBackwards { have: 7, got: 6 }
        );
        assert_eq!(mirror.block(&id).unwrap().content, "abcd");
    }

    /// A batched delivery whose events span the snapshot version only applies events above it.
    #[test]
    fn a_delivery_spanning_the_snapshot_version_must_not_double_apply() {
        let c = ctx();
        // The snapshot was read at version 6, with "ab" already in it.
        let b = block(c, 1, "ab");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);

        // One delivery carrying versions 5, 6 and 7. Versions 5 and 6 are the
        // "a" and "b" the snapshot already contains.
        mirror
            .receive(batched(
                c,
                vec![
                    (
                        5,
                        ContextChange::TextReplaced { block_id: id, content: "a".into(),
                        },
                    ),
                    (
                        6,
                        ContextChange::TextReplaced { block_id: id, content: "b".into(),
                        },
                    ),
                    (
                        7,
                        ContextChange::TextReplaced { block_id: id, content: "abc".into(),
                        },
                    ),
                ],
            ))
            .unwrap();

        mirror.apply_snapshot(vec![b], 6).unwrap();

        assert_eq!(
            mirror.block(&id).unwrap().content,
            "abc",
            "only the event ABOVE the snapshot version may be applied"
        );
    }

    /// Document order comes from the feed's positions, not from any ordering
    /// key on the snapshot — there isn't one on the wire.
    #[test]
    fn inserts_moves_and_deletes_maintain_document_order() {
        let c = ctx();
        let first = block(c, 1, "first");
        let first_id = first.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![first], 1).unwrap();

        let second = block(c, 2, "second");
        let second_id = second.id;
        let third = block(c, 3, "third");
        let third_id = third.id;

        // Append after first, then insert at the very beginning.
        mirror
            .receive(delivery(
                c,
                2,
                vec![ContextChange::BlockInserted {
                    block: Box::new(second),
                    after_id: Some(first_id),
                }],
            ))
            .unwrap();
        mirror
            .receive(delivery(
                c,
                3,
                vec![ContextChange::BlockInserted {
                    block: Box::new(third),
                    after_id: None,
                }],
            ))
            .unwrap();
        assert_eq!(
            mirror.blocks().iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![third_id, first_id, second_id]
        );

        // Move the head to the end, then delete the middle.
        mirror
            .receive(delivery(
                c,
                4,
                vec![ContextChange::BlockMoved {
                    block_id: third_id,
                    after_id: Some(second_id),
                }],
            ))
            .unwrap();
        mirror
            .receive(delivery(
                c,
                5,
                vec![ContextChange::BlockDeleted {
                    block_id: second_id,
                }],
            ))
            .unwrap();
        assert_eq!(
            mirror.blocks().iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![first_id, third_id]
        );
    }

    /// An anchor the mirror does not hold means it is stale or lost a
    /// delivery. Landing the block somewhere plausible instead would be the
    /// quiet wrongness this whole migration is about.
    #[test]
    fn an_unknown_anchor_is_an_error_not_a_guess() {
        let c = ctx();
        let b = block(c, 1, "only");
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 1).unwrap();

        let stranger = block(c, 99, "stranger");
        let stranger_id = stranger.id;
        let orphan = block(c, 100, "orphan");
        let err = mirror
            .receive(delivery(
                c,
                2,
                vec![ContextChange::BlockInserted {
                    block: Box::new(orphan),
                    after_id: Some(stranger_id),
                }],
            ))
            .unwrap_err();
        assert_eq!(err, MirrorError::UnknownBlock(stranger_id));
    }

    /// A delivery that fails partway poisons the mirror until rehydrated.
    #[test]
    fn a_half_applied_delivery_poisons_the_mirror() {
        let c = ctx();
        let b = block(c, 1, "start");
        let id = b.id;
        let stranger = block(c, 99, "never seen").id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 1).unwrap();

        // The first change applies; the second names a block this mirror does
        // not hold.
        let err = mirror
            .receive(batched(
                c,
                vec![
                    (
                        2,
                        ContextChange::TextReplaced { block_id: id, content: "start-ok".into(),
                        },
                    ),
                    (
                        3,
                        ContextChange::TextReplaced { block_id: stranger, content: "-boom".into(),
                        },
                    ),
                ],
            ))
            .unwrap_err();
        assert_eq!(err, MirrorError::UnknownBlock(stranger));

        // The version reflects the last change that actually landed, and the
        // mirror now refuses everything until it is rehydrated.
        assert_eq!(mirror.version(), 2);
        let refused = mirror
            .receive(delivery(
                c,
                4,
                vec![ContextChange::TextReplaced { block_id: id, content: "start-ok-more".into(),
                }],
            ))
            .unwrap_err();
        assert_eq!(refused, MirrorError::NeedsRehydration);

        // A fresh snapshot is the repair. Same block id — `block()` mints a new
        // principal each call, so rebuilding it from the id is the only way to
        // model the same block coming back.
        let mut healed = block(c, 1, "start-ok");
        healed.id = id;
        mirror.apply_snapshot(vec![healed], 3).unwrap();
        mirror
            .receive(delivery(
                c,
                4,
                vec![ContextChange::TextReplaced { block_id: id, content: "start-ok-more".into(),
                }],
            ))
            .expect("a rehydrated mirror works again");
        assert_eq!(mirror.block(&id).unwrap().content, "start-ok-more");
    }

    /// Two contexts have two version counters. Mixing them would make either
    /// one meaningless, so a stray delivery is refused rather than dropped.
    #[test]
    fn a_delivery_for_another_context_is_refused() {
        let mine = ctx();
        let theirs = ctx();
        let mut mirror = ContextMirror::new(mine);
        mirror.apply_snapshot(vec![], 1).unwrap();

        let err = mirror.receive(delivery(theirs, 2, vec![])).unwrap_err();
        assert_eq!(
            err,
            MirrorError::WrongContext {
                expected: mine,
                got: theirs
            }
        );
    }

    /// Rule 19's trap, as a test: a replace can keep the character count. A
    /// mirror that compared lengths would report no change here.
    #[test]
    fn a_replace_that_keeps_the_length_still_changes_the_text() {
        let c = ctx();
        let b = block(c, 1, "abcdef");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 1).unwrap();

        mirror
            .receive(delivery(
                c,
                2,
                vec![ContextChange::TextReplaced {
                    block_id: id,
                    content: "ABCdef".into(),
                }],
            ))
            .unwrap();
        assert_eq!(mirror.block(&id).unwrap().content, "ABCdef");
    }

    /// Status and metadata are ordinary facts on the same feed, so a tool's
    /// final output text and its completion arrive in ONE delivery — the race
    /// the old per-event surface allowed.
    #[test]
    fn one_delivery_carries_final_text_and_completion_together() {
        let c = ctx();
        let b = block(c, 1, "");
        let id = b.id;
        let mut mirror = ContextMirror::new(c);
        mirror.apply_snapshot(vec![b], 1).unwrap();

        // The text write and the completion are two kernel mutations, hence two
        // versions — but ONE delivery, which is the property under test: a
        // client never sees a finished tool with missing output.
        mirror
            .receive(batched(
                c,
                vec![
                    (
                        2,
                        ContextChange::TextReplaced { block_id: id, content: "done.\n".into(),
                        },
                    ),
                    (
                        3,
                        ContextChange::StatusChanged {
                            block_id: id,
                            status: Status::Done,
                        },
                    ),
                ],
            ))
            .unwrap();

        let seen = mirror.block(&id).unwrap();
        assert_eq!(seen.content, "done.\n");
        assert_eq!(seen.status, Status::Done);
    }

    #[test]
    fn text_poll_state_keeps_cursor_after_done_until_finished_and_drops_missing() {
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let mut mirror = ContextMirror::new(ctx);
        let running = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(kaijutsu_types::Role::Model)
            .status(Status::Running)
            .content("a")
            .build();
        mirror.apply_snapshot(vec![running], 1).unwrap();

        let mut poll = TextPollState::default();
        let r1 = kaijutsu_types::TextReadResponse {
            slices: vec![kaijutsu_types::TextReadSlice {
                block_id: id,
                generation: 42,
                is_append: false,
                offset: 0,
                len: 1,
                text: "a".into(),
                finished: false,
                missing: false,
                rate: 10.0,
                last_delta_age_ms: 10,
            }],
            next_poll_ms: 50,
        };
        poll.apply_response(&mut mirror, &r1);

        let done = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(kaijutsu_types::Role::Model)
            .status(Status::Done)
            .content("a")
            .build();
        mirror.apply_snapshot(vec![done], 2).unwrap();
        let reqs = poll.requests_for(&mirror);
        assert_eq!(reqs.len(), 1, "active cursor must be polled once more after StatusChanged(Done)");
        assert_eq!((reqs[0].generation, reqs[0].have), (42, 1));

        let r2 = kaijutsu_types::TextReadResponse {
            slices: vec![kaijutsu_types::TextReadSlice {
                block_id: id,
                generation: 0,
                is_append: false,
                offset: 0,
                len: 0,
                text: String::new(),
                finished: true,
                missing: true,
                rate: 0.0,
                last_delta_age_ms: 0,
            }],
            next_poll_ms: 0,
        };
        let (_changed, refetch) = poll.apply_response(&mut mirror, &r2);
        assert!(!refetch);
        assert!(poll.requests_for(&mirror).is_empty(), "missing slice must stop re-polling");
    }
}
