//! FlowBus pub/sub system for kernel event broadcasting with NATS-style subject matching.
//!
//! `*` matches one dot-separated token; `>` at the end matches one or more tokens.

use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, Status};
use kaijutsu_types::{BlockEventFilter, BlockFlowKind, ContextId, PrincipalId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OpSource {
    #[default]
    Local,
}

/// Check if a subject matches a NATS-style pattern (`*` = one token, `>` at end = one or more).
pub fn matches_pattern(pattern: &str, subject: &str) -> bool {
    let pattern_tokens: Vec<&str> = pattern.split('.').collect();
    let subject_tokens: Vec<&str> = subject.split('.').collect();

    let mut pi = 0;
    let mut si = 0;

    while pi < pattern_tokens.len() && si < subject_tokens.len() {
        match pattern_tokens[pi] {
            ">" => {
                // `>` must be at the end and matches one or more remaining tokens
                return pi == pattern_tokens.len() - 1 && si < subject_tokens.len();
            }
            "*" => {
                // `*` matches exactly one token
                pi += 1;
                si += 1;
            }
            token => {
                // Exact match required
                if token != subject_tokens[si] {
                    return false;
                }
                pi += 1;
                si += 1;
            }
        }
    }

    // Both must be exhausted for a match (unless pattern ends with `>`)
    pi == pattern_tokens.len() && si == subject_tokens.len()
}

/// Trait for payloads that know their static subject string.
pub trait HasSubject {
    fn subject(&self) -> &'static str;
}

/// Message published to a [`FlowBus`].
#[derive(Clone, Debug)]
pub struct FlowMessage<T> {
    pub topic: &'static str,
    pub payload: T,
    pub timestamp: Instant,
    /// Per-subscription, per-lane monotonic sequence number (starts at 1; 0 if unqueued).
    /// Gaps on [`TopicClass::Ordered`] only occur on termination; gaps on [`TopicClass::Timing`]
    /// indicate dropped beats.
    pub seq: u64,
    /// Last matching event of one publish group for this subscription.
    pub group_end: bool,
}

impl<T: HasSubject> FlowMessage<T> {
    pub fn new(topic: &'static str, payload: T) -> Self {
        Self {
            topic,
            payload,
            timestamp: Instant::now(),
            seq: 0,
            group_end: true,
        }
    }
}

/// How a topic handles a slow subscriber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopicClass {
    /// Lossless in publish order; overflow terminates only that subscription with [`FlowRecv::Terminated`].
    Ordered,
    /// Latency-first; drops oldest on overflow and drains ahead of `Ordered`.
    Timing,
}

/// Topic registry and delivery-class mapping for a flow domain.
pub trait FlowTopics {
    const TOPICS: &[&'static str];

    fn topic_class(_topic: &str) -> TopicClass {
        TopicClass::Ordered
    }
}

impl FlowTopics for BlockFlow {
    const TOPICS: &[&'static str] = &[
        "block.inserted",
        "block.text_appended",
        "block.text_replaced",
        "block.deleted",
        "block.status",
        "block.collapsed",
        "block.excluded",
        "block.moved",
        "block.output",
        "block.metadata",
        "block.spans",
        "block.context_switched",
        "block.render_cue",
        "block.beat_sync",
    ];

    fn topic_class(topic: &str) -> TopicClass {
        match topic {
            // Musical time directives: drop stale messages rather than queueing behind block traffic.
            "block.render_cue" | "block.beat_sync" => TopicClass::Timing,
            _ => TopicClass::Ordered,
        }
    }
}

impl FlowTopics for TurnFlow {
    const TOPICS: &[&'static str] = &["turn.requested", "turn.completed", "turn.failed"];
}

impl FlowTopics for EditorFlow {
    const TOPICS: &[&'static str] = &["editor.state_changed", "editor.closed", "editor.register_write", "editor.open_requested"];
}

/// Block-related flow events emitted by the block store (plus live directives).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum BlockFlow {
    Inserted {
        context_id: ContextId,
        block: Arc<BlockSnapshot>,
        after_id: Option<BlockId>,
        /// Context mutation version after this op, captured under the mutation lock for bridge ordering.
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    /// Text appended to the end of a block (classified under the mutation lock).
    TextAppended {
        context_id: ContextId,
        block_id: BlockId,
        suffix: Arc<str>,
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    /// Non-append text mutation (middle insert, delete, splice).
    TextReplaced {
        context_id: ContextId,
        block_id: BlockId,
        content: Arc<str>,
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    Deleted {
        context_id: ContextId,
        block_id: BlockId,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    StatusChanged {
        context_id: ContextId,
        block_id: BlockId,
        status: Status,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    CollapsedChanged {
        context_id: ContextId,
        block_id: BlockId,
        collapsed: bool,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    ExcludedChanged {
        context_id: ContextId,
        block_id: BlockId,
        excluded: bool,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    Moved {
        context_id: ContextId,
        block_id: BlockId,
        after_id: Option<BlockId>,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    OutputChanged {
        context_id: ContextId,
        block_id: BlockId,
        output: Option<kaijutsu_types::OutputData>,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    MetadataChanged {
        context_id: ContextId,
        block_id: BlockId,
        metadata: kaijutsu_types::BlockMetadata,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    /// Full current span/provenance projection for a block.
    SpansChanged {
        context_id: ContextId,
        block_id: BlockId,
        style_spans: Vec<kaijutsu_types::StyleSpan>,
        provenance: Option<kaijutsu_types::ProvenanceTag>,
        #[serde(default)]
        version: u64,
        #[serde(default)]
        source: OpSource,
    },

    ContextSwitched {
        context_id: ContextId,
    },

    /// Directive to render an audio/media cue on attached sinks.
    RenderCue {
        context_id: ContextId,
        cue: kaijutsu_audio::RenderCue,
    },

    /// Low-rate beat reference for sink phase slewing.
    BeatSync {
        context_id: ContextId,
        beat_ref: kaijutsu_audio::BeatRef,
    },
}

impl BlockFlow {
    pub fn subject(&self) -> &'static str {
        match self {
            Self::Inserted { .. } => "block.inserted",
            Self::TextAppended { .. } => "block.text_appended",
            Self::TextReplaced { .. } => "block.text_replaced",
            Self::Deleted { .. } => "block.deleted",
            Self::StatusChanged { .. } => "block.status",
            Self::CollapsedChanged { .. } => "block.collapsed",
            Self::ExcludedChanged { .. } => "block.excluded",
            Self::Moved { .. } => "block.moved",
            Self::OutputChanged { .. } => "block.output",
            Self::MetadataChanged { .. } => "block.metadata",
            Self::SpansChanged { .. } => "block.spans",
            Self::ContextSwitched { .. } => "block.context_switched",
            Self::RenderCue { .. } => "block.render_cue",
            Self::BeatSync { .. } => "block.beat_sync",
        }
    }

    pub fn context_id(&self) -> ContextId {
        match self {
            Self::Inserted { context_id, .. }
            | Self::TextAppended { context_id, .. }
            | Self::TextReplaced { context_id, .. }
            | Self::Deleted { context_id, .. }
            | Self::StatusChanged { context_id, .. }
            | Self::CollapsedChanged { context_id, .. }
            | Self::ExcludedChanged { context_id, .. }
            | Self::Moved { context_id, .. }
            | Self::OutputChanged { context_id, .. }
            | Self::MetadataChanged { context_id, .. }
            | Self::SpansChanged { context_id, .. }
            | Self::ContextSwitched { context_id, .. }
            | Self::RenderCue { context_id, .. }
            | Self::BeatSync { context_id, .. } => *context_id,
        }
    }

    pub fn block_id(&self) -> Option<&BlockId> {
        match self {
            Self::Inserted { block, .. } => Some(&block.id),
            Self::TextAppended { block_id, .. }
            | Self::TextReplaced { block_id, .. }
            | Self::Deleted { block_id, .. }
            | Self::StatusChanged { block_id, .. }
            | Self::CollapsedChanged { block_id, .. }
            | Self::ExcludedChanged { block_id, .. }
            | Self::Moved { block_id, .. }
            | Self::OutputChanged { block_id, .. }
            | Self::MetadataChanged { block_id, .. }
            | Self::SpansChanged { block_id, .. } => Some(block_id),
            Self::ContextSwitched { .. } | Self::RenderCue { .. } | Self::BeatSync { .. } => None,
        }
    }

    /// Context post-mutation version, or `None` for non-block directives.
    pub fn version(&self) -> Option<u64> {
        match self {
            Self::Inserted { version, .. }
            | Self::TextAppended { version, .. }
            | Self::TextReplaced { version, .. }
            | Self::Deleted { version, .. }
            | Self::StatusChanged { version, .. }
            | Self::CollapsedChanged { version, .. }
            | Self::ExcludedChanged { version, .. }
            | Self::Moved { version, .. }
            | Self::OutputChanged { version, .. }
            | Self::MetadataChanged { version, .. }
            | Self::SpansChanged { version, .. } => Some(*version),
            Self::ContextSwitched { .. } | Self::RenderCue { .. } | Self::BeatSync { .. } => None,
        }
    }

    pub fn block_kind(&self) -> Option<BlockKind> {
        match self {
            Self::Inserted { block, .. } => Some(block.kind),
            _ => None,
        }
    }

    pub fn source(&self) -> OpSource {
        match self {
            Self::Inserted { source, .. }
            | Self::TextAppended { source, .. }
            | Self::TextReplaced { source, .. }
            | Self::Deleted { source, .. }
            | Self::StatusChanged { source, .. }
            | Self::CollapsedChanged { source, .. }
            | Self::ExcludedChanged { source, .. }
            | Self::Moved { source, .. }
            | Self::OutputChanged { source, .. }
            | Self::MetadataChanged { source, .. }
            | Self::SpansChanged { source, .. } => *source,
            Self::ContextSwitched { .. } | Self::RenderCue { .. } | Self::BeatSync { .. } => {
                OpSource::Local
            }
        }
    }

    /// Wire event discriminant, or `None` for internal-only events
    /// (`TextAppended`, retired from the wire in version 7 in favor of `readText`).
    pub fn kind(&self) -> Option<BlockFlowKind> {
        Some(match self {
            Self::Inserted { .. } => BlockFlowKind::Inserted,
            Self::TextAppended { .. } => return None,
            Self::TextReplaced { .. } => BlockFlowKind::TextReplaced,
            Self::Deleted { .. } => BlockFlowKind::Deleted,
            Self::StatusChanged { .. } => BlockFlowKind::StatusChanged,
            Self::CollapsedChanged { .. } => BlockFlowKind::CollapsedChanged,
            Self::ExcludedChanged { .. } => BlockFlowKind::ExcludedChanged,
            Self::Moved { .. } => BlockFlowKind::Moved,
            Self::OutputChanged { .. } => BlockFlowKind::OutputChanged,
            Self::MetadataChanged { .. } => BlockFlowKind::MetadataChanged,
            Self::SpansChanged { .. } => BlockFlowKind::SpansChanged,
            Self::ContextSwitched { .. } => BlockFlowKind::ContextSwitched,
            Self::RenderCue { .. } => BlockFlowKind::RenderCue,
            Self::BeatSync { .. } => BlockFlowKind::BeatSync,
        })
    }

    pub fn matches_filter(&self, filter: &BlockEventFilter) -> bool {
        // Render/sync directives bypass block-log filters so every attached sink receives them.
        if matches!(self, Self::RenderCue { .. } | Self::BeatSync { .. }) {
            return true;
        }
        if !filter.event_types.is_empty()
            && !self.kind().is_some_and(|k| filter.event_types.contains(&k))
        {
            return false;
        }
        if !filter.context_ids.is_empty() && !filter.context_ids.contains(&self.context_id()) {
            return false;
        }
        if !filter.block_kinds.is_empty()
            && let Some(bk) = self.block_kind()
            && !filter.block_kinds.contains(&bk)
        {
            return false;
        }
        true
    }
}

impl HasSubject for BlockFlow {
    fn subject(&self) -> &'static str {
        BlockFlow::subject(self)
    }
}

// Per-subscription bounded pub/sub

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Notify;

/// Default depth of a subscription's ordered queue (override via `KAIJUTSU_FLOW_QUEUE_DEPTH`).
pub const DEFAULT_ORDERED_QUEUE_DEPTH: usize = 8192;

/// Depth of a subscription's timing (drop-oldest) ring.
pub const DEFAULT_TIMING_QUEUE_DEPTH: usize = 64;

pub const FLOW_QUEUE_DEPTH_ENV: &str = "KAIJUTSU_FLOW_QUEUE_DEPTH";

/// Resolve the ordered queue depth from [`FLOW_QUEUE_DEPTH_ENV`], warning on invalid values.
pub fn configured_queue_depth() -> usize {
    match std::env::var(FLOW_QUEUE_DEPTH_ENV) {
        Err(_) => DEFAULT_ORDERED_QUEUE_DEPTH,
        Ok(raw) => match raw.trim().parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => {
                tracing::warn!(
                    value = %raw,
                    default = DEFAULT_ORDERED_QUEUE_DEPTH,
                    "{FLOW_QUEUE_DEPTH_ENV} is not a positive integer — using the default",
                );
                DEFAULT_ORDERED_QUEUE_DEPTH
            }
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowTermination {
    pub topic: &'static str,
    pub delivered: u64,
    pub capacity: usize,
}

impl std::fmt::Display for FlowTermination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "subscription terminated: queue of {} full on topic {} after {} events",
            self.capacity, self.topic, self.delivered
        )
    }
}

#[derive(Debug)]
pub enum FlowRecv<T> {
    Message(FlowMessage<T>),
    /// Subscription overflowed and was cut off; consumer must resync.
    Terminated(FlowTermination),
}

struct SlotState<T> {
    ordered: VecDeque<FlowMessage<T>>,
    timing: VecDeque<FlowMessage<T>>,
    /// Separate per-lane seqs so dropped timing events don't create holes in ordered seqs.
    next_seq: u64,
    next_timing_seq: u64,
    delivered: u64,
    timing_dropped: u64,
    terminated: Option<FlowTermination>,
    /// Guards against logging termination more than once before the handle drops.
    logged: bool,
    reported: bool,
}

type FlowFilter<T> = Box<dyn Fn(&T) -> bool + Send + Sync>;

struct SubscriberSlot<T> {
    topics: Vec<&'static str>,
    pattern: String,
    filter: Option<FlowFilter<T>>,
    ordered_capacity: usize,
    timing_capacity: usize,
    state: Mutex<SlotState<T>>,
    notify: Notify,
}

impl<T: Clone> SubscriberSlot<T> {
    fn matches(&self, topic: &str) -> bool {
        self.topics.contains(&topic)
    }

    fn matches_message(&self, msg: &FlowMessage<T>) -> bool {
        self.matches(msg.topic) && self.filter.as_ref().is_none_or(|f| f(&msg.payload))
    }

    fn offer(&self, mut msg: FlowMessage<T>, class: TopicClass) -> bool {
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(poisoned) => poisoned.into_inner(),
        };
        if st.terminated.is_some() {
            return false;
        }
        match class {
            TopicClass::Timing => {
                if st.timing.len() >= self.timing_capacity {
                    st.timing.pop_front();
                    st.timing_dropped += 1;
                }
                msg.seq = st.next_timing_seq;
                st.next_timing_seq += 1;
                st.timing.push_back(msg);
            }
            TopicClass::Ordered => {
                if st.ordered.len() >= self.ordered_capacity {
                    let info = FlowTermination {
                        topic: msg.topic,
                        delivered: st.delivered,
                        capacity: self.ordered_capacity,
                    };
                    st.ordered.clear();
                    st.terminated = Some(info);
                    drop(st);
                    self.notify.notify_one();
                    return false;
                }
                msg.seq = st.next_seq;
                st.next_seq += 1;
                st.ordered.push_back(msg);
            }
        }
        drop(st);
        self.notify.notify_one();
        true
    }

    /// Pop the next event, draining the timing lane first.
    fn pop(&self) -> Option<FlowRecv<T>> {
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(msg) = st.timing.pop_front() {
            st.delivered += 1;
            return Some(FlowRecv::Message(msg));
        }
        if let Some(msg) = st.ordered.pop_front() {
            st.delivered += 1;
            return Some(FlowRecv::Message(msg));
        }
        if let Some(info) = st.terminated.clone()
            && !st.reported
        {
            st.reported = true;
            return Some(FlowRecv::Terminated(info));
        }
        None
    }

    fn is_terminated(&self) -> bool {
        match self.state.lock() {
            Ok(st) => st.terminated.is_some(),
            Err(poisoned) => poisoned.into_inner().terminated.is_some(),
        }
    }

    fn finished(&self) -> bool {
        match self.state.lock() {
            Ok(st) => st.reported,
            Err(poisoned) => poisoned.into_inner().reported,
        }
    }
}

struct BusInner<T: Clone + Send + 'static> {
    subs: Mutex<Vec<Weak<SubscriberSlot<T>>>>,
    topics: HashSet<&'static str>,
    ordered_capacity: usize,
    timing_capacity: usize,
    created: AtomicU64,
}

impl<T: Clone + Send + 'static> Drop for BusInner<T> {
    fn drop(&mut self) {
        // Wake waiters so `recv()` sees the closed bus instead of parking forever.
        if let Ok(subs) = self.subs.lock() {
            for weak in subs.iter() {
                if let Some(slot) = weak.upgrade() {
                    slot.notify.notify_one();
                }
            }
        }
    }
}

/// Type-parameterized pub/sub bus with per-subscription bounded queues.
pub struct FlowBus<T: Clone + Send + 'static> {
    inner: Arc<BusInner<T>>,
}

impl<T: Clone + Send + 'static> std::fmt::Debug for FlowBus<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowBus")
            .field("topics", &self.inner.topics)
            .field("ordered_capacity", &self.inner.ordered_capacity)
            .field("timing_capacity", &self.inner.timing_capacity)
            .field("subscribers", &self.subscriber_count())
            .finish()
    }
}

impl<T: Clone + Send + HasSubject + FlowTopics + 'static> FlowBus<T> {
    pub fn with_topics(ordered_capacity: usize) -> Self {
        Self::with_capacities(ordered_capacity, DEFAULT_TIMING_QUEUE_DEPTH)
    }

    pub fn with_capacities(ordered_capacity: usize, timing_capacity: usize) -> Self {
        Self {
            inner: Arc::new(BusInner {
                subs: Mutex::new(Vec::new()),
                topics: T::TOPICS.iter().copied().collect(),
                ordered_capacity: ordered_capacity.max(1),
                timing_capacity: timing_capacity.max(1),
                created: AtomicU64::new(0),
            }),
        }
    }

    pub fn new(capacity: usize) -> Self {
        Self::with_topics(capacity)
    }

    /// Subscribe to messages matching a NATS-style pattern.
    /// Patterns matching nothing return a subscription whose `recv()` stays pending.
    pub fn subscribe(&self, pattern: &str) -> Subscription<T> {
        self.subscribe_inner(pattern, None)
    }

    /// Subscribe to messages matching `pattern` and `filter` (evaluated at publish time).
    pub fn subscribe_filtered(
        &self,
        pattern: &str,
        filter: impl Fn(&T) -> bool + Send + Sync + 'static,
    ) -> Subscription<T> {
        self.subscribe_inner(pattern, Some(Box::new(filter)))
    }

    fn subscribe_inner(
        &self,
        pattern: &str,
        filter: Option<FlowFilter<T>>,
    ) -> Subscription<T> {
        let topics: Vec<&'static str> = self
            .inner
            .topics
            .iter()
            .filter(|topic| matches_pattern(pattern, topic))
            .copied()
            .collect();

        if topics.is_empty() {
            return Subscription {
                slot: None,
                bus: Arc::downgrade(&self.inner),
            };
        }

        let slot = Arc::new(SubscriberSlot {
            topics,
            pattern: pattern.to_string(),
            filter,
            ordered_capacity: self.inner.ordered_capacity,
            timing_capacity: self.inner.timing_capacity,
            state: Mutex::new(SlotState {
                ordered: VecDeque::new(),
                timing: VecDeque::new(),
                next_seq: 1,
                next_timing_seq: 1,
                delivered: 0,
                timing_dropped: 0,
                terminated: None,
                logged: false,
                reported: false,
            }),
            notify: Notify::new(),
        });

        if let Ok(mut subs) = self.inner.subs.lock() {
            subs.retain(|w| w.strong_count() > 0);
            subs.push(Arc::downgrade(&slot));
        }
        self.inner.created.fetch_add(1, Ordering::Relaxed);

        Subscription {
            slot: Some(slot),
            bus: Arc::downgrade(&self.inner),
        }
    }
}

impl<T: Clone + Send + HasSubject + FlowTopics + 'static> FlowBus<T> {
    /// Publish a payload (non-blocking). Returns the number of accepting subscriptions.
    pub fn publish(&self, payload: T) -> usize {
        self.dispatch(payload)
    }

    /// Publish an atomic group of ordered events without interleaving other publishers.
    pub fn publish_batch(&self, payloads: Vec<T>) -> usize {
        let messages: Vec<_> = payloads.into_iter().map(|payload| {
            let topic = payload.subject();
            assert_eq!(T::topic_class(topic), TopicClass::Ordered,
                "timing events must not be grouped");
            FlowMessage::new(topic, payload)
        }).collect();
        self.dispatch_messages(&messages)
    }

    fn dispatch(&self, payload: T) -> usize {
        let message = FlowMessage::new(payload.subject(), payload);
        self.dispatch_messages(std::slice::from_ref(&message))
    }

    fn dispatch_messages(&self, messages: &[FlowMessage<T>]) -> usize {
        for message in messages {
            if !self.inner.topics.contains(message.topic) {
                debug_assert!(false, "published to unregistered topic {:?}", message.topic);
                tracing::error!(topic = message.topic, "published to unknown topic — dropped");
                return 0;
            }
        }

        let mut delivered = 0usize;
        let mut kicked: Vec<(String, FlowTermination)> = Vec::new();
        {
            let mut subs = match self.inner.subs.lock() {
                Ok(subs) => subs,
                Err(poisoned) => poisoned.into_inner(),
            };
            subs.retain(|weak| {
                let Some(slot) = weak.upgrade() else {
                    return false;
                };
                let mut matching = messages.iter().filter(|m| slot.matches_message(m)).peekable();
                if matching.peek().is_none() { return true; }
                let mut accepted = true;
                while let Some(message) = matching.next() {
                    let mut message = message.clone();
                    message.group_end = matching.peek().is_none();
                    let class = T::topic_class(message.topic);
                    if !slot.offer(message, class) {
                        accepted = false;
                        break;
                    }
                }
                if accepted {
                    delivered += 1;
                    return true;
                }
                // Log first termination once; slot stays in `subs` until handle drops.
                if let Ok(mut st) = slot.state.lock()
                    && !st.logged
                    && let Some(info) = st.terminated.clone()
                {
                    st.logged = true;
                    kicked.push((slot.pattern.clone(), info));
                }
                true
            });
        }

        for (pattern, info) in kicked {
            tracing::error!(
                pattern = %pattern,
                topic = info.topic,
                delivered = info.delivered,
                capacity = info.capacity,
                "FlowBus subscription terminated — consumer fell behind; \
                 it will be told, not silently truncated"
            );
        }
        delivered
    }
}

impl<T: Clone + Send + 'static> FlowBus<T> {
    /// Number of live subscriptions (a wildcard subscription counts once).
    pub fn subscriber_count(&self) -> usize {
        match self.inner.subs.lock() {
            Ok(subs) => subs.iter().filter(|w| w.strong_count() > 0).count(),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .filter(|w| w.strong_count() > 0)
                .count(),
        }
    }

    /// Number of live subscriptions matching `topic`.
    pub fn topic_subscribers(&self, topic: &str) -> usize {
        let subs = match self.inner.subs.lock() {
            Ok(subs) => subs,
            Err(poisoned) => poisoned.into_inner(),
        };
        subs.iter()
            .filter_map(|w| w.upgrade())
            .filter(|slot| slot.matches(topic))
            .count()
    }

    pub fn capacity(&self) -> usize {
        self.inner.ordered_capacity
    }
}

impl<T: Clone + Send + 'static> Clone for FlowBus<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

/// Live subscription to one or more FlowBus topics. Dropping unsubscribes.
pub struct Subscription<T: Clone + Send + 'static> {
    slot: Option<Arc<SubscriberSlot<T>>>,
    bus: Weak<BusInner<T>>,
}

impl<T: Clone + Send + 'static> Subscription<T> {
    /// Receive the next event (or `None` when the bus closes or termination was reported).
    pub async fn recv_event(&mut self) -> Option<FlowRecv<T>> {
        let Some(slot) = self.slot.clone() else {
            return std::future::pending().await;
        };
        loop {
            if let Some(ev) = slot.pop() {
                return Some(ev);
            }
            if slot.finished() {
                return None;
            }
            self.bus.upgrade()?;
            // `notify_one` stores a permit so publishes between `pop` and await aren't lost.
            slot.notify.notified().await;
        }
    }

    /// Receive the next message (`None` covers both bus close and overflow termination).
    pub async fn recv(&mut self) -> Option<FlowMessage<T>> {
        match self.recv_event().await {
            Some(FlowRecv::Message(msg)) => Some(msg),
            Some(FlowRecv::Terminated(info)) => {
                tracing::error!(
                    topic = info.topic,
                    delivered = info.delivered,
                    capacity = info.capacity,
                    "flow subscription terminated — this consumer's view is \
                     incomplete and it is not resyncing"
                );
                None
            }
            None => None,
        }
    }

    /// Non-blocking receive of the next event.
    pub fn try_recv_event(&mut self) -> Option<FlowRecv<T>> {
        self.slot.as_ref().and_then(|slot| slot.pop())
    }

    /// Non-blocking receive of the next message.
    pub fn try_recv(&mut self) -> Option<FlowMessage<T>> {
        match self.try_recv_event() {
            Some(FlowRecv::Message(msg)) => Some(msg),
            Some(FlowRecv::Terminated(info)) => {
                tracing::error!(
                    topic = info.topic,
                    delivered = info.delivered,
                    "flow subscription terminated (try_recv)"
                );
                None
            }
            None => None,
        }
    }

    /// Whether this subscription was terminated for falling behind.
    pub fn is_terminated(&self) -> bool {
        self.slot.as_ref().is_some_and(|slot| slot.is_terminated())
    }

    /// How many messages this subscription has handed out.
    pub fn delivered(&self) -> u64 {
        self.slot.as_ref().map_or(0, |slot| {
            match slot.state.lock() {
                Ok(st) => st.delivered,
                Err(p) => p.into_inner().delivered,
            }
        })
    }

    /// Timing-lane events dropped because this consumer was behind. Always 0
    /// for a subscription with no timing topics; never a termination cause.
    pub fn timing_dropped(&self) -> u64 {
        self.slot.as_ref().map_or(0, |slot| {
            match slot.state.lock() {
                Ok(st) => st.timing_dropped,
                Err(p) => p.into_inner().timing_dropped,
            }
        })
    }

    /// The topics this subscription resolved to.
    pub fn topics(&self) -> Vec<&'static str> {
        self.slot.as_ref().map(|s| s.topics.clone()).unwrap_or_default()
    }
}

impl<T: Clone + Send + 'static> std::fmt::Debug for Subscription<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.slot {
            None => f.write_str("Subscription::empty"),
            Some(slot) => f
                .debug_struct("Subscription")
                .field("pattern", &slot.pattern)
                .field("topics", &slot.topics)
                .field("terminated", &slot.is_terminated())
                .finish(),
        }
    }
}

// Turn Flow Events

/// Why a turn stopped (maps 1:1 to ACP `stopReason` / capnp `TurnStopReason`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnStopReason {
    #[default]
    EndTurn,
    Cancelled {
        /// `true` if aborted mid-stream; `false` if stopped cleanly between calls.
        immediate: bool,
    },
    MaxTokens,
    /// Reserved for capnp enum-ordinal stability.
    MaxIterations,
}

impl TurnStopReason {
    /// False only for a hard cancel (`immediate: true`) which severs the stream mid-token.
    pub fn output_is_complete(self) -> bool {
        !matches!(self, Self::Cancelled { immediate: true })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::Cancelled { immediate: false } => "cancelled_soft",
            Self::Cancelled { immediate: true } => "cancelled_immediate",
            Self::MaxTokens => "max_tokens",
            Self::MaxIterations => "max_iterations",
        }
    }
}

/// Whether a turn was prompted interactively or driven autonomously by the kernel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnOrigin {
    #[default]
    Interactive,
    Autonomous,
}

impl TurnOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Autonomous => "autonomous",
        }
    }
}

/// Live observations of admitted model turns (not journaled).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TurnFlow {
    Requested {
        turn_id: kaijutsu_types::TurnId,
        context_id: ContextId,
        after_block_id: BlockId,
        content: String,
        principal_id: PrincipalId,
        #[serde(default)]
        continuation_epoch: Option<i64>,
    },

    Completed {
        turn_id: kaijutsu_types::TurnId,
        context_id: ContextId,
        principal_id: PrincipalId,
        #[serde(default)]
        output_block_id: Option<BlockId>,
        #[serde(default)]
        reason: TurnStopReason,
        #[serde(default)]
        origin: TurnOrigin,
    },

    /// Turn failed on an error (cancellations use `Completed { reason: Cancelled { .. } }`).
    Failed {
        turn_id: kaijutsu_types::TurnId,
        context_id: ContextId,
        principal_id: PrincipalId,
        error: String,
        #[serde(default)]
        origin: TurnOrigin,
    },
}

impl TurnFlow {
    pub fn turn_id(&self) -> kaijutsu_types::TurnId {
        match self {
            Self::Requested { turn_id, .. } | Self::Completed { turn_id, .. }
                | Self::Failed { turn_id, .. } => *turn_id,
        }
    }

    /// Get the subject string for this event.
    pub fn subject(&self) -> &'static str {
        match self {
            Self::Requested { .. } => "turn.requested",
            Self::Completed { .. } => "turn.completed",
            Self::Failed { .. } => "turn.failed",
        }
    }

    /// Get the context ID for this event.
    pub fn context_id(&self) -> ContextId {
        match self {
            Self::Requested { context_id, .. } => *context_id,
            Self::Completed { context_id, .. } => *context_id,
            Self::Failed { context_id, .. } => *context_id,
        }
    }
}

impl HasSubject for TurnFlow {
    fn subject(&self) -> &'static str {
        TurnFlow::subject(self)
    }
}

// Editor Flow Events

/// Editor-session push events for the in-app vi editor.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum EditorFlow {
    /// Delivered only to subscriptions of `typists`, the session's opener
    /// principals (`EditorSessions::session_typists`) when it was published.
    StateChanged {
        session_id: u64,
        state: crate::editor::EditorState,
        typists: Vec<kaijutsu_types::PrincipalId>,
    },
    /// As [`Self::StateChanged`]: `typists` are captured before the session is removed.
    Closed {
        session_id: u64,
        typists: Vec<kaijutsu_types::PrincipalId>,
    },
    /// Register write replicated to all connections of `principal` except `origin`.
    RegisterWrite {
        principal: kaijutsu_types::PrincipalId,
        origin: Option<kaijutsu_types::SessionId>,
        seq: u64,
        write: kaijutsu_types::editor::RegisterWrite,
    },
    /// `principal` opened `session_id`; their renderers take the screen.
    /// Delivered only to that principal's editor subscriptions.
    OpenRequested {
        principal: kaijutsu_types::PrincipalId,
        session_id: u64,
        state: crate::editor::EditorState,
    },
}

impl EditorFlow {
    pub fn subject(&self) -> &'static str {
        match self {
            Self::StateChanged { .. } => "editor.state_changed",
            Self::Closed { .. } => "editor.closed",
            Self::RegisterWrite { .. } => "editor.register_write",
            Self::OpenRequested { .. } => "editor.open_requested",
        }
    }

    pub fn session_id(&self) -> Option<u64> {
        match self {
            Self::StateChanged { session_id, .. }
            | Self::Closed { session_id, .. }
            | Self::OpenRequested { session_id, .. } => Some(*session_id),
            Self::RegisterWrite { .. } => None,
        }
    }
}

impl HasSubject for EditorFlow {
    fn subject(&self) -> &'static str {
        EditorFlow::subject(self)
    }
}

// Approval-Ledger Flow Events

/// Invalidation signal indicating the approval ledger moved (subscribers poll the ledger).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum LedgerFlow {
    Changed {
        /// SQLite generation bumped in the committing transaction.
        generation: i64,
    },
}

impl LedgerFlow {
    pub fn subject(&self) -> &'static str {
        match self {
            Self::Changed { .. } => "ledger.changed",
        }
    }

    pub fn generation(&self) -> i64 {
        match self {
            Self::Changed { generation } => *generation,
        }
    }
}

impl HasSubject for LedgerFlow {
    fn subject(&self) -> &'static str {
        LedgerFlow::subject(self)
    }
}

impl FlowTopics for LedgerFlow {
    const TOPICS: &[&'static str] = &["ledger.changed"];

    /// Timing lane: drop-oldest without terminating, since only the latest generation matters.
    fn topic_class(_topic: &str) -> TopicClass {
        TopicClass::Timing
    }
}

// Operational Weather Flow Events

/// Operational weather update emitted off-clock on a `Timing` lane.
///
/// Slow subscribers drop stale snapshots rather than stalling the sampler or
/// terminating the subscription; zero subscribers is a no-op.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WeatherFlow {
    Updated {
        weather: Arc<crate::weather::SystemWeather>,
    },
}

impl WeatherFlow {
    pub fn subject(&self) -> &'static str {
        match self {
            Self::Updated { .. } => "weather.updated",
        }
    }

    pub fn weather(&self) -> &Arc<crate::weather::SystemWeather> {
        match self {
            Self::Updated { weather } => weather,
        }
    }
}

impl HasSubject for WeatherFlow {
    fn subject(&self) -> &'static str {
        WeatherFlow::subject(self)
    }
}

impl FlowTopics for WeatherFlow {
    const TOPICS: &[&'static str] = &["weather.updated"];

    /// Timing lane: drop-oldest without terminating, since only the freshest weather matters.
    fn topic_class(_topic: &str) -> TopicClass {
        TopicClass::Timing
    }
}

// Shared FlowBus Handles

pub type SharedBlockFlowBus = Arc<FlowBus<BlockFlow>>;
pub type SharedTurnFlowBus = Arc<FlowBus<TurnFlow>>;
pub type SharedEditorFlowBus = Arc<FlowBus<EditorFlow>>;
pub type SharedLedgerFlowBus = Arc<FlowBus<LedgerFlow>>;
pub type SharedWeatherFlowBus = Arc<FlowBus<WeatherFlow>>;

pub fn shared_block_flow_bus(capacity: usize) -> SharedBlockFlowBus {
    Arc::new(FlowBus::new(capacity))
}

pub fn shared_turn_flow_bus(capacity: usize) -> SharedTurnFlowBus {
    Arc::new(FlowBus::new(capacity))
}

pub fn shared_editor_flow_bus(capacity: usize) -> SharedEditorFlowBus {
    Arc::new(FlowBus::new(capacity))
}

pub fn shared_ledger_flow_bus(capacity: usize) -> SharedLedgerFlowBus {
    Arc::new(FlowBus::new(capacity))
}

pub fn shared_weather_flow_bus(capacity: usize) -> SharedWeatherFlowBus {
    Arc::new(FlowBus::new(capacity))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::Role;
    use kaijutsu_types::PrincipalId;

    #[test]
    fn test_pattern_matching_exact() {
        assert!(matches_pattern("block.inserted", "block.inserted"));
        assert!(!matches_pattern("block.inserted", "block.deleted"));
        assert!(!matches_pattern("block.inserted", "block.inserted.extra"));
    }

    #[test]
    fn test_pattern_matching_single_wildcard() {
        assert!(matches_pattern("block.*", "block.inserted"));
        assert!(matches_pattern("block.*", "block.deleted"));
        assert!(matches_pattern("block.*", "block.status"));
        assert!(!matches_pattern("block.*", "block.text.edited"));
        assert!(!matches_pattern("block.*", "user.joined"));
    }

    #[test]
    fn test_pattern_matching_multi_wildcard() {
        assert!(matches_pattern("block.>", "block.inserted"));
        assert!(matches_pattern("block.>", "block.text.edited"));
        assert!(matches_pattern("block.>", "block.a.b.c.d"));
        assert!(!matches_pattern("block.>", "user.joined"));
    }

    #[test]
    fn test_pattern_matching_mixed() {
        assert!(matches_pattern("*.inserted", "block.inserted"));
        assert!(matches_pattern("*.inserted", "user.inserted"));
        assert!(!matches_pattern("*.inserted", "block.deleted"));
        assert!(matches_pattern("block.*.done", "block.status.done"));
        assert!(!matches_pattern("block.*.done", "block.done"));
    }

    #[test]
    fn test_block_flow_subjects() {
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let block = BlockSnapshot::text(id, None, Role::User, "test");

        assert_eq!(
            BlockFlow::Inserted {
                context_id: ctx,
                block: Arc::new(block),
                after_id: None,
                version: 1,
                source: OpSource::Local,
            }
            .subject(),
            "block.inserted"
        );

        assert_eq!(
            BlockFlow::Deleted {
                context_id: ctx,
                block_id: id,
                version: 1,
                source: OpSource::Local,
            }
            .subject(),
            "block.deleted"
        );

        assert_eq!(
            BlockFlow::StatusChanged {
                context_id: ctx,
                block_id: id,
                status: Status::Done,
                version: 1,
                source: OpSource::Local,
            }
            .subject(),
            "block.status"
        );

        assert_eq!(
            BlockFlow::CollapsedChanged {
                context_id: ctx,
                block_id: id,
                collapsed: true,
                version: 1,
                source: OpSource::Local,
            }
            .subject(),
            "block.collapsed"
        );

        assert_eq!(
            BlockFlow::Moved {
                context_id: ctx,
                block_id: id,
                after_id: None,
                version: 1,
                source: OpSource::Local,
            }
            .subject(),
            "block.moved"
        );
    }

    /// Regression: rpc.rs semantic index watcher subscribes to "block.status".
    #[test]
    fn test_status_changed_subject_is_block_status() {
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let flow = BlockFlow::StatusChanged {
            context_id: ctx,
            block_id: id,
            status: Status::Done,
            version: 1,
            source: OpSource::Local,
        };
        assert_eq!(flow.subject(), "block.status");
    }

    #[tokio::test]
    async fn test_topic_isolation() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut status_sub = bus.subscribe("block.status");

        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);

        // Publish 10 TextAppended (high-throughput noise)
        for _ in 0..10 {
            bus.publish(BlockFlow::TextAppended {
                context_id: ctx,
                block_id: id,
                suffix: Arc::from("x"),
                version: 1,
                source: OpSource::Local,
            });
        }

        // Publish 1 StatusChanged
        bus.publish(BlockFlow::StatusChanged {
            context_id: ctx,
            block_id: id,
            status: Status::Done,
            version: 2,
            source: OpSource::Local,
        });

        // status_sub should see exactly 1 message (no TextAppended noise)
        let msg = status_sub.try_recv().expect("should receive StatusChanged");
        assert_eq!(msg.topic, "block.status");
        assert!(
            status_sub.try_recv().is_none(),
            "should have no more messages"
        );
    }

    /// Subscribe to "block.*", publish one of each variant, assert all received.
    #[tokio::test]
    async fn test_wildcard_receives_all_topics() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut sub = bus.subscribe("block.*");

        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let block = Arc::new(BlockSnapshot::text(id, None, Role::User, "test"));

        bus.publish(BlockFlow::Inserted {
            context_id: ctx,
            block: block.clone(),
            after_id: None,
            version: 1,
            source: OpSource::Local,
        });
        bus.publish(BlockFlow::TextAppended {
            context_id: ctx,
            block_id: id,
            suffix: Arc::from("x"),
            version: 2,
            source: OpSource::Local,
        });
        bus.publish(BlockFlow::Deleted {
            context_id: ctx,
            block_id: id,
            version: 3,
            source: OpSource::Local,
        });
        bus.publish(BlockFlow::StatusChanged {
            context_id: ctx,
            block_id: id,
            status: Status::Done,
            version: 4,
            source: OpSource::Local,
        });
        bus.publish(BlockFlow::CollapsedChanged {
            context_id: ctx,
            block_id: id,
            collapsed: true,
            version: 5,
            source: OpSource::Local,
        });
        bus.publish(BlockFlow::Moved {
            context_id: ctx,
            block_id: id,
            after_id: None,
            version: 6,
            source: OpSource::Local,
        });
        bus.publish(BlockFlow::TextReplaced {
            context_id: ctx,
            block_id: id,
            content: Arc::from("y"),
            version: 7,
            source: OpSource::Local,
        });

        // All 7 variants should be received
        let mut count = 0;
        while sub.try_recv().is_some() {
            count += 1;
        }
        assert_eq!(count, 7, "wildcard should receive all 7 topic variants");
    }

    /// Subscribe to "block.inserted", publish 1000 TextAppended + 1 Inserted,
    /// assert exactly 1 message received.
    #[tokio::test]
    async fn test_exact_subscribe_zero_overhead() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut sub = bus.subscribe("block.inserted");

        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);

        for _ in 0..1000 {
            bus.publish(BlockFlow::TextAppended {
                context_id: ctx,
                block_id: id,
                suffix: Arc::from("x"),
                version: 1,
                source: OpSource::Local,
            });
        }

        let block = Arc::new(BlockSnapshot::text(id, None, Role::User, "hello"));
        bus.publish(BlockFlow::Inserted {
            context_id: ctx,
            block,
            after_id: None,
            version: 1001,
            source: OpSource::Local,
        });

        // Should get exactly 1 message — no TextAppended noise
        let msg = sub.try_recv().expect("should receive Inserted");
        assert_eq!(msg.topic, "block.inserted");
        assert!(sub.try_recv().is_none());
    }

    /// Two subscribers to different topics see only their events.
    #[tokio::test]
    async fn test_multi_subscriber_independence() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut inserted_sub = bus.subscribe("block.inserted");
        let mut status_sub = bus.subscribe("block.status");

        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let block = Arc::new(BlockSnapshot::text(id, None, Role::User, "x"));

        bus.publish(BlockFlow::Inserted {
            context_id: ctx,
            block,
            after_id: None,
            version: 1,
            source: OpSource::Local,
        });
        bus.publish(BlockFlow::StatusChanged {
            context_id: ctx,
            block_id: id,
            status: Status::Running,
            version: 2,
            source: OpSource::Local,
        });

        assert!(inserted_sub.try_recv().is_some());
        assert!(inserted_sub.try_recv().is_none());
        assert!(status_sub.try_recv().is_some());
        assert!(status_sub.try_recv().is_none());
    }

    /// One subscription counts once, however many topics its pattern spans —
    /// the queue is per-subscription now, not per-topic-channel. `topic_subscribers`
    /// still answers the producer's question ("is anyone listening to THIS?").
    #[test]
    fn test_subscriber_count_counts_subscriptions() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        assert_eq!(bus.subscriber_count(), 0);

        let _s1 = bus.subscribe("block.inserted");
        assert_eq!(bus.subscriber_count(), 1);

        let _s2 = bus.subscribe("block.status");
        assert_eq!(bus.subscriber_count(), 2);

        // A wildcard is ONE subscriber with one queue, not one per topic.
        let s3 = bus.subscribe("block.*");
        assert_eq!(bus.subscriber_count(), 3);
        assert_eq!(s3.topics().len(), BlockFlow::TOPICS.len());

        // Per-topic interest: the exact subscriber plus the wildcard.
        assert_eq!(bus.topic_subscribers("block.inserted"), 2);
        assert_eq!(bus.topic_subscribers("block.text_appended"), 1);
        assert_eq!(bus.topic_subscribers("nope.nothing"), 0);

        // Dropping a subscription reaps it.
        drop(s3);
        assert_eq!(bus.subscriber_count(), 2);
        assert_eq!(bus.topic_subscribers("block.text_appended"), 0);
    }

    /// Subscribe to a pattern that matches no topics.
    #[test]
    fn test_empty_subscription() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut sub = bus.subscribe("nonexistent.topic");
        assert!(sub.try_recv().is_none());
    }

    /// Every subject in TOPICS must have a pre-created channel. (We can't
    /// construct a BlockFlow whose subject() is unregistered — and publishing
    /// to an unknown topic now debug_asserts — so we verify the forward
    /// direction here; the exhaustive `*_all_subjects_in_topics` tests cover
    /// the reverse, that every variant's subject() is registered.)
    #[test]
    fn test_publish_to_unknown_topic_returns_zero() {
        // Verify that all known subjects ARE routable.
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        for &topic in BlockFlow::TOPICS {
            assert!(
                bus.inner.topics.contains(topic),
                "topic {} should exist",
                topic
            );
        }
    }

    /// Two subscribers to the same Inserted event share the same Arc allocation.
    #[tokio::test]
    async fn test_arc_payload_clone_is_cheap() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut sub1 = bus.subscribe("block.inserted");
        let mut sub2 = bus.subscribe("block.inserted");

        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let block = Arc::new(BlockSnapshot::text(id, None, Role::User, "shared"));

        bus.publish(BlockFlow::Inserted {
            context_id: ctx,
            block,
            after_id: None,
            version: 1,
            source: OpSource::Local,
        });

        let msg1 = sub1.try_recv().expect("sub1 should receive");
        let msg2 = sub2.try_recv().expect("sub2 should receive");

        // Both subscribers should have the same Arc (pointer equality)
        if let (
            BlockFlow::Inserted { block: b1, .. },
            BlockFlow::Inserted { block: b2, .. },
        ) = (&msg1.payload, &msg2.payload)
        {
            assert!(Arc::ptr_eq(b1, b2), "block Arcs should share allocation");
        } else {
            panic!("expected Inserted events");
        }
    }

    /// Async publish/subscribe with background task.
    #[tokio::test]
    async fn test_async_publish_subscribe() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(16);
        let mut sub = bus.subscribe("block.*");

        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let block = Arc::new(BlockSnapshot::text(id, None, Role::User, "test"));

        let bus_clone = bus.clone();
        let block_clone = block.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            bus_clone.publish(BlockFlow::Inserted {
                context_id: ctx,
                block: block_clone,
                after_id: None,
                version: 1,
                source: OpSource::Local,
            });
        });

        let msg = tokio::time::timeout(std::time::Duration::from_millis(100), sub.recv())
            .await
            .expect("timeout")
            .expect("no message");

        assert_eq!(msg.topic, "block.inserted");
    }

    #[tokio::test]
    async fn test_turn_flow_topics() {
        let bus: FlowBus<TurnFlow> = FlowBus::new(16);
        let mut sub = bus.subscribe("turn.requested");

        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let after = BlockId::new(ctx, principal, 7);

        let delivered = bus.publish(TurnFlow::Requested {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: ctx,
            after_block_id: after,
            content: "explore the auth module".into(),
            principal_id: principal,
            continuation_epoch: None,
        });
        assert_eq!(delivered, 1, "exactly one subscriber should receive it");

        let msg = sub.try_recv().expect("should receive the turn request");
        assert_eq!(msg.topic, "turn.requested");
        match msg.payload {
            TurnFlow::Requested {
                turn_id: _,
                context_id,
                after_block_id,
                content,
                principal_id,
                continuation_epoch,
            } => {
                assert_eq!(context_id, ctx);
                assert_eq!(after_block_id, after);
                assert_eq!(content, "explore the auth module");
                assert_eq!(principal_id, principal);
                assert_eq!(continuation_epoch, None);
            }
            other => panic!("expected Requested, got {other:?}"),
        }
        assert!(sub.try_recv().is_none(), "no duplicate delivery");
    }

    #[tokio::test]
    async fn test_turn_flow_outcome_topics() {
        let bus: FlowBus<TurnFlow> = FlowBus::new(16);
        let mut completed_sub = bus.subscribe("turn.completed");
        let mut failed_sub = bus.subscribe("turn.failed");

        let ctx = ContextId::new();
        let principal = PrincipalId::new();

        let delivered = bus.publish(TurnFlow::Completed {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: ctx,
            principal_id: principal,
            output_block_id: None,
            reason: TurnStopReason::EndTurn,
            origin: TurnOrigin::Autonomous,
        });
        assert_eq!(delivered, 1, "exactly one subscriber on turn.completed");

        let delivered = bus.publish(TurnFlow::Failed {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: ctx,
            principal_id: principal,
            error: "boom".into(),
            origin: TurnOrigin::Autonomous,
        });
        assert_eq!(delivered, 1, "exactly one subscriber on turn.failed");

        let msg = completed_sub.try_recv().expect("should receive completion");
        assert_eq!(msg.topic, "turn.completed");
        match msg.payload {
            TurnFlow::Completed {
                context_id,
                principal_id,
                ..
            } => {
                assert_eq!(context_id, ctx);
                assert_eq!(principal_id, principal);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert!(completed_sub.try_recv().is_none(), "no duplicate completion");

        let msg = failed_sub.try_recv().expect("should receive failure");
        assert_eq!(msg.topic, "turn.failed");
        match msg.payload {
            TurnFlow::Failed {
                turn_id: _,
                context_id,
                principal_id,
                error,
                origin,
            } => {
                assert_eq!(context_id, ctx);
                assert_eq!(principal_id, principal);
                assert_eq!(error, "boom");
                assert_eq!(origin, TurnOrigin::Autonomous);
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(failed_sub.try_recv().is_none(), "no duplicate failure");

        // Cross-topic isolation: completed sub never saw the failure.
        assert!(
            completed_sub.try_recv().is_none(),
            "turn.completed must not receive turn.failed"
        );
    }

    #[tokio::test]
    async fn completed_carries_output_block_id() {
        let bus: FlowBus<TurnFlow> = FlowBus::new(16);
        let mut sub = bus.subscribe("turn.completed");

        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let output = BlockId::new(ctx, principal, 42);

        bus.publish(TurnFlow::Completed {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: ctx,
            principal_id: principal,
            output_block_id: Some(output),
            reason: TurnStopReason::EndTurn,
            origin: TurnOrigin::Autonomous,
        });
        let msg = sub.try_recv().expect("should receive completion");
        match msg.payload {
            TurnFlow::Completed {
                output_block_id, ..
            } => assert_eq!(output_block_id, Some(output), "the model block id rides Completed"),
            other => panic!("expected Completed, got {other:?}"),
        }

        // A turn that produced no text publishes `None` — not an error.
        bus.publish(TurnFlow::Completed {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: ctx,
            principal_id: principal,
            output_block_id: None,
            reason: TurnStopReason::EndTurn,
            origin: TurnOrigin::Autonomous,
        });
        let msg = sub.try_recv().expect("should receive the second completion");
        match msg.payload {
            TurnFlow::Completed {
                output_block_id, ..
            } => assert_eq!(output_block_id, None, "no text → None, never a fabricated id"),
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// `#[serde(default)]` — an older in-process payload (or a serialized form
    /// that predates the field) decodes with `output_block_id = None` rather
    /// than failing. TurnFlow is FlowBus-only, but the default keeps the field
    /// purely additive against any future serialization of the enum.
    #[test]
    fn completed_output_block_id_defaults_when_absent() {
        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        // A JSON form lacking the field — decodes to None via #[serde(default)].
        let json = serde_json::json!({
            "Completed": { "turn_id": kaijutsu_types::TurnId::new(),
                "context_id": ctx,
                "principal_id": principal
            }
        });
        let decoded: TurnFlow =
            serde_json::from_value(json).expect("Completed decodes without output_block_id");
        match decoded {
            TurnFlow::Completed {
                output_block_id, ..
            } => assert_eq!(output_block_id, None),
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// `reason` and `origin` are additive the same way `output_block_id` was: a
    /// payload that predates them decodes to the conservative defaults rather
    /// than failing. `EndTurn` is honest for an old `Completed` (cancels used to
    /// ride `Failed`); `Interactive` is the origin that feeds no autonomous
    /// machinery, so a missing field can never spuriously fire the OODA Act.
    #[test]
    fn completed_reason_and_origin_default_when_absent() {
        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let json = serde_json::json!({
            "Completed": { "turn_id": kaijutsu_types::TurnId::new(), "context_id": ctx, "principal_id": principal }
        });
        let decoded: TurnFlow =
            serde_json::from_value(json).expect("Completed decodes without reason/origin");
        match decoded {
            TurnFlow::Completed { reason, origin, .. } => {
                assert_eq!(reason, TurnStopReason::EndTurn);
                assert_eq!(origin, TurnOrigin::Interactive);
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        let json = serde_json::json!({
            "Failed": { "turn_id": kaijutsu_types::TurnId::new(), "context_id": ctx, "principal_id": principal, "error": "boom" }
        });
        let decoded: TurnFlow =
            serde_json::from_value(json).expect("Failed decodes without origin");
        match decoded {
            TurnFlow::Failed { origin, .. } => assert_eq!(origin, TurnOrigin::Interactive),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A cancelled turn is a `Completed` with a reason, never a bare error
    /// string — the whole point of the structured stop reason. Soft and hard
    /// cancels stay distinguishable, because only the hard one severs the phrase.
    #[test]
    fn cancel_is_a_completed_reason_not_a_failure() {
        let soft = TurnStopReason::Cancelled { immediate: false };
        let hard = TurnStopReason::Cancelled { immediate: true };
        assert_ne!(soft, hard, "soft and hard cancels are distinguishable");

        // Only a hard cancel leaves a half-written phrase behind.
        assert!(
            soft.output_is_complete(),
            "a soft cancel lets the in-flight model call finish"
        );
        assert!(
            !hard.output_is_complete(),
            "a hard cancel aborts mid-token — the output is a fragment"
        );

        // Every non-cancel ending leaves a whole phrase.
        for reason in [
            TurnStopReason::EndTurn,
            TurnStopReason::MaxTokens,
            TurnStopReason::MaxIterations,
        ] {
            assert!(reason.output_is_complete(), "{reason:?} closes the message");
        }
    }

    /// The stop-reason names are the ACP `stopReason` vocabulary and the capnp
    /// enumerant names. They are wire-visible, so pin them.
    #[test]
    fn stop_reason_names_are_stable() {
        assert_eq!(TurnStopReason::EndTurn.as_str(), "end_turn");
        assert_eq!(
            TurnStopReason::Cancelled { immediate: false }.as_str(),
            "cancelled_soft"
        );
        assert_eq!(
            TurnStopReason::Cancelled { immediate: true }.as_str(),
            "cancelled_immediate"
        );
        assert_eq!(TurnStopReason::MaxTokens.as_str(), "max_tokens");
        assert_eq!(TurnStopReason::MaxIterations.as_str(), "max_iterations");
        assert_eq!(TurnOrigin::Interactive.as_str(), "interactive");
        assert_eq!(TurnOrigin::Autonomous.as_str(), "autonomous");
    }

    /// Round-trip every stop reason through serde so a future journaling or
    /// cross-process hop can't silently collapse two endings into one.
    #[test]
    fn stop_reason_round_trips_through_serde() {
        for reason in [
            TurnStopReason::EndTurn,
            TurnStopReason::Cancelled { immediate: false },
            TurnStopReason::Cancelled { immediate: true },
            TurnStopReason::MaxTokens,
            TurnStopReason::MaxIterations,
        ] {
            let json = serde_json::to_string(&reason).expect("serialize");
            let back: TurnStopReason = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, reason, "{json} must round-trip");
        }
    }

    // Exhaustive subject-in-TOPICS guards (match without `_` fails compile on new variants)

    fn assert_subjects_registered<T: HasSubject>(variants: &[T], topics: &[&'static str]) {
        for v in variants {
            let subject = v.subject();
            assert!(
                topics.contains(&subject),
                "subject {subject:?} is not in TOPICS {topics:?} — \
                 FlowBus will drop publishes to it"
            );
        }
    }

    #[test]
    fn test_block_flow_all_subjects_in_topics() {
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let block = Arc::new(BlockSnapshot::text(id, None, Role::User, "test"));

        let variants = vec![
            BlockFlow::Inserted {
                context_id: ctx,
                block: block.clone(),
                after_id: None,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::Deleted {
                context_id: ctx,
                block_id: id,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::StatusChanged {
                context_id: ctx,
                block_id: id,
                status: Status::Done,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::CollapsedChanged {
                context_id: ctx,
                block_id: id,
                collapsed: true,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::ExcludedChanged {
                context_id: ctx,
                block_id: id,
                excluded: true,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::Moved {
                context_id: ctx,
                block_id: id,
                after_id: None,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::OutputChanged {
                context_id: ctx,
                block_id: id,
                output: None,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::MetadataChanged {
                context_id: ctx,
                block_id: id,
                metadata: kaijutsu_types::BlockMetadata::default(),
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::SpansChanged {
                context_id: ctx,
                block_id: id,
                style_spans: Vec::new(),
                provenance: None,
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::TextAppended {
                context_id: ctx,
                block_id: id,
                suffix: Arc::from("!"),
                version: 1,
                source: OpSource::Local,
            },
            BlockFlow::TextReplaced {
                context_id: ctx,
                block_id: id,
                content: Arc::from("hello"),
                version: 2,
                source: OpSource::Local,
            },
            BlockFlow::ContextSwitched { context_id: ctx },
            BlockFlow::RenderCue {
                context_id: ctx,
                cue: kaijutsu_audio::RenderCue::now_inline("audio/wav", vec![1, 2, 3]),
            },
            BlockFlow::BeatSync {
                context_id: ctx,
                beat_ref: kaijutsu_audio::BeatRef::new(0.0, 2.0),
            },
        ];

        // Exhaustiveness gate: a new variant without an arm here breaks
        // compilation, forcing this test (and TOPICS) to be updated.
        for v in &variants {
            match v {
                BlockFlow::Inserted { .. }
                | BlockFlow::TextAppended { .. }
                | BlockFlow::TextReplaced { .. }
                | BlockFlow::Deleted { .. }
                | BlockFlow::StatusChanged { .. }
                | BlockFlow::CollapsedChanged { .. }
                | BlockFlow::ExcludedChanged { .. }
                | BlockFlow::Moved { .. }
                | BlockFlow::OutputChanged { .. }
                | BlockFlow::MetadataChanged { .. }
                | BlockFlow::SpansChanged { .. }
                | BlockFlow::ContextSwitched { .. }
                | BlockFlow::RenderCue { .. }
                | BlockFlow::BeatSync { .. } => {}
            }
        }

        assert_subjects_registered(&variants, BlockFlow::TOPICS);
    }

    #[test]
    fn render_cue_bypasses_matches_filter_unconditionally() {
        let ctx = ContextId::new();
        let other_ctx = ContextId::new();
        let flow = BlockFlow::RenderCue {
            context_id: ctx,
            cue: kaijutsu_audio::RenderCue::now_inline("audio/wav", vec![1, 2, 3]),
        };

        let constrained = kaijutsu_types::BlockEventFilter {
            context_ids: vec![other_ctx],
            event_types: vec![kaijutsu_types::BlockFlowKind::StatusChanged],
            block_kinds: vec![],
        };
        assert!(
            flow.matches_filter(&constrained),
            "RenderCue must bypass context/event-type filtering unconditionally"
        );
    }

    #[test]
    fn test_turn_flow_subjects_and_admission_identity() {
        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let after = BlockId::new(ctx, principal, 1);
        let variants = vec![
            TurnFlow::Requested {
                turn_id: kaijutsu_types::TurnId::new(),
                context_id: ctx,
                after_block_id: after,
                content: "go".into(),
                principal_id: principal,
                continuation_epoch: None,
            },
            TurnFlow::Completed {
                turn_id: kaijutsu_types::TurnId::new(),
                context_id: ctx,
                principal_id: principal,
                output_block_id: None,
                reason: TurnStopReason::EndTurn,
                origin: TurnOrigin::Autonomous,
            },
            TurnFlow::Failed {
                turn_id: kaijutsu_types::TurnId::new(),
                context_id: ctx,
                principal_id: principal,
                error: "boom".into(),
                origin: TurnOrigin::Autonomous,
            },
        ];

        for v in &variants {
            match v {
                TurnFlow::Requested { .. }
                | TurnFlow::Completed { .. }
                | TurnFlow::Failed { .. } => {}
            }
            let mut json = serde_json::to_value(v).unwrap();
            let decoded: TurnFlow = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(decoded.turn_id(), v.turn_id());
            json.as_object_mut().unwrap().values_mut().next().unwrap()
                .as_object_mut().unwrap().remove("turn_id");
            assert!(serde_json::from_value::<TurnFlow>(json).is_err(),
                "a missing admission ID must not invent a different turn");
        }

        assert_subjects_registered(&variants, TurnFlow::TOPICS);
    }

    // Backpressure contract

    fn text_op(ctx: ContextId, id: BlockId, byte: u8) -> BlockFlow {
        BlockFlow::TextAppended {
            context_id: ctx,
            block_id: id,
            suffix: Arc::from(char::from(byte).to_string()),
            version: byte as u64,
            source: OpSource::Local,
        }
    }

    #[test]
    fn publish_groups_end_at_each_subscribers_last_matching_topic() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(8);
        let mut all = bus.subscribe("block.>");
        let mut texts = bus.subscribe("block.text_appended");
        let mut statuses = bus.subscribe("block.status");
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        assert_eq!(bus.publish_batch(vec![
            text_op(ctx, id, 1),
            BlockFlow::StatusChanged { context_id: ctx, block_id: id, status: Status::Done,
                version: 1, source: OpSource::Local },
            text_op(ctx, id, 2),
        ]), 3);
        for (sub, ends) in [(&mut all, vec![false, false, true]), (&mut texts, vec![false, true]),
            (&mut statuses, vec![true])]
        {
            for (i, end) in ends.into_iter().enumerate() {
                let message = sub.try_recv().unwrap();
                assert_eq!(message.group_end, end);
                assert_eq!(message.seq, i as u64 + 1);
            }
            assert!(sub.try_recv_event().is_none());
        }
    }

    #[test]
    fn group_overflow_terminates_only_the_full_subscriber() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(1);
        let mut all = bus.subscribe("block.>");
        let mut texts = bus.subscribe("block.text_appended");
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        assert_eq!(bus.publish_batch(vec![text_op(ctx, id, 1),
            BlockFlow::StatusChanged { context_id: ctx, block_id: id, status: Status::Done,
                version: 1, source: OpSource::Local },
        ]), 1);
        assert!(matches!(all.try_recv_event(), Some(FlowRecv::Terminated(_))));
        assert!(texts.try_recv().unwrap().group_end);
        assert!(!texts.is_terminated());
    }

    #[test]
    fn concurrent_publishers_keep_groups_contiguous() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(512);
        let mut sub = bus.subscribe("block.>");
        let ctx = ContextId::new();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let bus = &bus;
                scope.spawn(move || {
                    let id = BlockId::new(ctx, PrincipalId::new(), 1);
                    for _ in 0..16 {
                        bus.publish_batch(vec![text_op(ctx, id, 1), text_op(ctx, id, 2)]);
                    }
                });
            }
        });
        for _ in 0..128 {
            let first = sub.try_recv().unwrap();
            let second = sub.try_recv().unwrap();
            assert!(!first.group_end);
            assert!(second.group_end);
            assert_eq!(first.payload.block_id(), second.payload.block_id());
            assert_eq!(first.seq + 1, second.seq);
        }
        assert!(sub.try_recv_event().is_none());
    }

    #[tokio::test]
    async fn slow_subscriber_is_terminated_and_fast_one_loses_nothing() {
        let bus: FlowBus<BlockFlow> = FlowBus::with_capacities(32, 8);
        let mut fast = bus.subscribe("block.text_appended");
        let mut slow = bus.subscribe("block.text_appended");

        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);

        const BURST: usize = 500;
        let started = std::time::Instant::now();
        for i in 0..BURST {
            bus.publish(text_op(ctx, id, (i % 251) as u8));
            // The fast subscriber keeps up; the slow one never reads.
            let got = fast.try_recv_event().expect("fast subscriber has an event");
            match got {
                FlowRecv::Message(msg) => {
                    assert_eq!(
                        msg.seq,
                        i as u64 + 1,
                        "per-subscription seq is contiguous — no silent gap"
                    );
                    match msg.payload {
                        BlockFlow::TextAppended { ref suffix, .. } => {
                            assert_eq!(
                                suffix.chars().next(),
                                Some(char::from((i % 251) as u8)),
                                "content arrives intact, in order"
                            )
                        }
                        ref other => panic!("expected TextAppended, got {other:?}"),
                    }
                }
                FlowRecv::Terminated(info) => {
                    panic!("the fast subscriber must never be terminated: {info}")
                }
            }
        }
        // (c) A stalled subscriber must not slow the producer down. This is a
        // generous bound; the point is "no blocking", not a benchmark.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "publishing must never wait on a stalled subscriber (took {:?})",
            started.elapsed()
        );

        // (b) The slow one learns it was cut off, explicitly.
        assert!(slow.is_terminated(), "the slow subscriber is terminated");
        let ev = slow.recv_event().await.expect("a termination is reported");
        match ev {
            FlowRecv::Terminated(info) => {
                assert_eq!(info.topic, "block.text_appended");
                assert_eq!(info.capacity, 32);
            }
            FlowRecv::Message(_) => panic!("a terminated subscription reports the kick first"),
        }
        // Reported exactly once, then the stream is over.
        assert!(
            slow.recv_event().await.is_none(),
            "the termination is reported once, then the subscription is finished"
        );
    }

    /// `recv()` (the historical `Option` surface) reports a termination as
    /// end-of-stream, and `is_terminated()` distinguishes it from a closed bus.
    /// In-process consumers keep compiling; the ones that care ask.
    #[tokio::test]
    async fn terminated_reads_as_end_of_stream_on_the_option_surface() {
        let bus: FlowBus<BlockFlow> = FlowBus::with_capacities(4, 4);
        let mut sub = bus.subscribe("block.text_appended");
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        for i in 0..64 {
            bus.publish(text_op(ctx, id, i as u8));
        }
        // The backlog is dropped on termination — the consumer is rebuilding
        // from scratch anyway, so buffered events are pure waste.
        assert!(sub.recv().await.is_none());
        assert!(sub.is_terminated(), "and it can tell WHY the stream ended");
    }

    #[tokio::test]
    async fn turn_completion_survives_block_firehose_pressure() {
        let blocks: FlowBus<BlockFlow> = FlowBus::with_capacities(16, 8);
        let turns: FlowBus<TurnFlow> = FlowBus::with_capacities(16, 8);

        // A client-shaped consumer: subscribed to both, reading neither
        // while the firehose runs.
        let _block_sub = blocks.subscribe("block.*");
        let mut turn_sub = turns.subscribe("turn.completed");

        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let id = BlockId::new(ctx, principal, 1);
        for i in 0..5_000 {
            blocks.publish(text_op(ctx, id, i as u8));
        }

        let delivered = turns.publish(TurnFlow::Completed {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: ctx,
            principal_id: principal,
            output_block_id: Some(id),
            reason: TurnStopReason::EndTurn,
            origin: TurnOrigin::Interactive,
        });
        assert_eq!(delivered, 1, "the turn subscriber is still live and healthy");

        let ev = turn_sub.recv_event().await.expect("completion arrives");
        match ev {
            FlowRecv::Message(msg) => assert_eq!(msg.topic, "turn.completed"),
            FlowRecv::Terminated(info) => {
                panic!("block pressure must not terminate the turn stream: {info}")
            }
        }
        assert!(!turn_sub.is_terminated());
    }

    #[tokio::test]
    async fn timing_lane_drops_oldest_and_never_terminates() {
        let bus: FlowBus<BlockFlow> = FlowBus::with_capacities(4096, 4);
        let mut sub = bus.subscribe("block.*");
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);

        // Ordered backlog first, then a burst of beats.
        for i in 0..100 {
            bus.publish(text_op(ctx, id, i as u8));
        }
        for i in 0..40 {
            bus.publish(BlockFlow::BeatSync {
                context_id: ctx,
                beat_ref: kaijutsu_audio::BeatRef::new(i as f64, 2.0),
            });
        }

        assert!(!sub.is_terminated(), "a beat backlog never kicks a subscriber");
        assert_eq!(sub.timing_dropped(), 36, "oldest beats dropped, newest kept");

        // Latency-first: the beats come out AHEAD of the queued text ops.
        for _ in 0..4 {
            let msg = sub.try_recv().expect("a beat");
            assert_eq!(
                msg.topic, "block.beat_sync",
                "the timing lane is drained before the ordered backlog"
            );
        }
        let msg = sub.try_recv().expect("then the ordered backlog");
        assert_eq!(msg.topic, "block.text_appended");
    }

    #[tokio::test]
    async fn ordered_lane_preserves_cross_topic_publish_order() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut sub = bus.subscribe("block.*");
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);
        let block = Arc::new(BlockSnapshot::text(id, None, Role::Model, ""));

        bus.publish(BlockFlow::Inserted {
            context_id: ctx,
            block,
            after_id: None,
            version: 0,
            source: OpSource::Local,
        });
        bus.publish(text_op(ctx, id, 1));
        bus.publish(text_op(ctx, id, 2));
        bus.publish(BlockFlow::StatusChanged {
            context_id: ctx,
            block_id: id,
            status: Status::Done,
            version: 3,
            source: OpSource::Local,
        });

        let seen: Vec<&'static str> = std::iter::from_fn(|| sub.try_recv().map(|m| m.topic))
            .collect();
        assert_eq!(
            seen,
            vec![
                "block.inserted",
                "block.text_appended",
                "block.text_appended",
                "block.status"
            ],
            "a status patch never overtakes the text ops it follows"
        );
    }

    /// Two subscriptions of the same publishes get independent, each-contiguous
    /// sequence numbers. The contract a client asserts on: a gap can only mean
    /// "terminated or reconnected", never silent loss.
    #[tokio::test]
    async fn seq_is_per_subscription_and_starts_at_one() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(64);
        let mut early = bus.subscribe("block.text_appended");
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);

        bus.publish(text_op(ctx, id, 1));
        bus.publish(text_op(ctx, id, 2));
        let mut late = bus.subscribe("block.text_appended");
        bus.publish(text_op(ctx, id, 3));

        let early_seqs: Vec<u64> = std::iter::from_fn(|| early.try_recv().map(|m| m.seq)).collect();
        let late_seqs: Vec<u64> = std::iter::from_fn(|| late.try_recv().map(|m| m.seq)).collect();
        assert_eq!(early_seqs, vec![1, 2, 3]);
        assert_eq!(
            late_seqs,
            vec![1],
            "a late subscriber starts its own count at 1 — seq is per-subscription"
        );
    }

    #[tokio::test]
    async fn termination_is_announced_once_not_once_per_publish() {
        let bus: FlowBus<BlockFlow> = FlowBus::with_capacities(4, 4);
        let sub = bus.subscribe("block.text_appended");
        let ctx = ContextId::new();
        let id = BlockId::new(ctx, PrincipalId::new(), 1);

        // Overflow, then keep publishing at the dead subscriber.
        for i in 0..200 {
            bus.publish(text_op(ctx, id, i as u8));
        }
        assert!(sub.is_terminated());

        // The `logged` latch is what bounds the log volume; assert it directly
        // (the tracing output itself is not capturable here).
        let slot = sub.slot.as_ref().expect("a live slot");
        assert!(
            slot.state.lock().unwrap().logged,
            "the termination was announced"
        );

        // And the publisher still refuses to slow down or block on it.
        let started = std::time::Instant::now();
        for i in 0..1_000 {
            bus.publish(text_op(ctx, id, i as u8));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "publishing past a dead subscriber must stay cheap"
        );
    }

    /// A dropped bus wakes its waiters instead of parking them forever, so a
    /// `while let Some(..) = sub.recv().await` consumer exits at shutdown.
    #[tokio::test]
    async fn dropping_the_bus_ends_waiting_subscriptions() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(8);
        let mut sub = bus.subscribe("block.text_appended");
        let handle = tokio::spawn(async move { sub.recv().await.is_none() });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(bus);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("the waiter must wake when the bus goes away")
            .expect("task");
        assert!(ended);
    }

    /// The queue-depth knob is an env override, and a bad value is loud rather
    /// than silently substituted with something nobody asked for.
    #[test]
    fn queue_depth_default_is_generous() {
        assert_eq!(DEFAULT_ORDERED_QUEUE_DEPTH, 8192);
        assert_eq!(FLOW_QUEUE_DEPTH_ENV, "KAIJUTSU_FLOW_QUEUE_DEPTH");
        // Unset in the test process → the default.
        assert!(configured_queue_depth() >= 1);
    }

    /// A predicate-filtered subscription never enqueues or overflows on
    /// non-matching traffic, while delivering matching events normally.
    #[test]
    fn subscribe_filtered_ignores_other_contexts_without_overflow() {
        let bus: FlowBus<BlockFlow> = FlowBus::new(4);
        let ctx_a = ContextId::new();
        let ctx_b = ContextId::new();
        let id_a = BlockId::new(ctx_a, PrincipalId::new(), 1);
        let id_b = BlockId::new(ctx_b, PrincipalId::new(), 1);

        let mut sub_a = bus.subscribe_filtered("block.*", move |flow| flow.context_id() == ctx_a);

        // Flood ctx_b with far more events than sub_a's capacity (4).
        for i in 0..32u8 {
            bus.publish(text_op(ctx_b, id_b, i));
        }

        // sub_a must still be empty (never woken) and live (not terminated).
        assert!(sub_a.try_recv().is_none());
        assert!(!sub_a.is_terminated());

        // Now publish for ctx_a — arrives cleanly.
        bus.publish(text_op(ctx_a, id_a, 7));
        let msg = sub_a.try_recv().expect("matching event must be delivered");
        assert_eq!(msg.payload.context_id(), ctx_a);
        assert!(msg.group_end);
    }

    /// WeatherFlow uses the Timing lane: zero subscribers is drop-safe, and a
    /// slow subscriber drops oldest snapshots without terminating.
    #[test]
    fn weather_flow_uses_timing_lane_drop_oldest_and_no_sub_is_safe() {
        let bus: FlowBus<WeatherFlow> = FlowBus::with_capacities(4, 2);
        let cold = Arc::new(crate::weather::SystemWeather::cold(5_000));
        assert_eq!(bus.publish(WeatherFlow::Updated { weather: Arc::clone(&cold) }), 0);

        let mut sub = bus.subscribe("weather.updated");
        for seq in 1..=5u64 {
            let mut w = crate::weather::SystemWeather::cold(5_000);
            w.sample_seq = seq;
            w.sampled_at_ms = seq * 1_000;
            w.stale = false;
            assert_eq!(bus.publish(WeatherFlow::Updated { weather: Arc::new(w) }), 1);
        }
        assert!(!sub.is_terminated(), "Timing lane must never terminate slow subscribers");
        assert_eq!(sub.timing_dropped(), 3);
        let first = sub.try_recv().expect("4th sample retained");
        let second = sub.try_recv().expect("5th sample retained");
        assert_eq!(first.payload.weather().sample_seq, 4);
        assert_eq!(second.payload.weather().sample_seq, 5);
        assert!(sub.try_recv().is_none());
    }
}
