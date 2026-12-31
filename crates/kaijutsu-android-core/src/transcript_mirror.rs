//! The foreground transcript's ordered feed and pull-based text previews.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use kaijutsu_client::context_feed::TextPollState;
use kaijutsu_client::{ActorHandle, ConnectionStatus, ContextChange, ContextDelivery, ContextMirror, FeedEvent};
use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContextId, Role, Status, TextReadResponse};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

const DRAIN_LIMIT: usize = 256;
const CATCH_UP_GRACE: Duration = Duration::from_millis(100);
const MAX_TEXT_REQUESTS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MirrorPoll {
    Unchanged,
    Changed,
    Rehydrate,
}

pub(crate) struct TranscriptMirror {
    mirror: ContextMirror,
    feed: mpsc::Receiver<FeedEvent>,
    epoch: u64,
    valid: bool,
    text: TextPollState,
    open: HashSet<BlockId>,
    text_offset: usize,
    sensitive: bool,
}

impl TranscriptMirror {
    pub(crate) async fn attach(actor: &ActorHandle, context: ContextId) -> Result<Self, String> {
        let epoch = actor.connection_epoch();
        let (mirror, feed) = actor.hydrate_context(context).await.map_err(|e| e.to_string())?;
        let transcript = Self::new(mirror, feed, epoch);
        if !transcript.is_current(actor) {
            return Err("connection changed during transcript attach".into());
        }
        Ok(transcript)
    }

    fn new(mirror: ContextMirror, feed: mpsc::Receiver<FeedEvent>, epoch: u64) -> Self {
        let mut transcript = Self {
            mirror, feed, epoch, valid: true, text: TextPollState::default(),
            open: HashSet::new(), text_offset: 0, sensitive: false,
        };
        transcript.reset_text();
        transcript
    }

    pub(crate) fn context(&self) -> ContextId { self.mirror.context_id() }
    pub(crate) fn blocks(&self) -> &[BlockSnapshot] { self.mirror.blocks() }
    pub(crate) fn version(&self) -> u64 { self.mirror.version() }
    pub(crate) fn requires_authorized_snapshot(&self) -> bool { self.sensitive }

    /// Install an authorized keyframe from this same connection epoch. Queued
    /// events at or below its version are covered by the keyframe.
    pub(crate) fn rebase(&mut self, blocks: Vec<BlockSnapshot>, version: u64) -> Result<(), String> {
        if !self.valid || version < self.version() {
            self.valid = false;
            return Err("transcript feed needs a new subscription".into());
        }
        self.mirror.apply_snapshot(blocks, version).map_err(|e| {
            self.valid = false;
            e.to_string()
        })?;
        self.reset_text();
        Ok(())
    }

    fn reset_text(&mut self) {
        self.text.clear();
        self.open.clear();
        self.text_offset = 0;
        for block in self.mirror.blocks() {
            self.sensitive |= is_sensitive(block);
            if previews_text(block) {
                self.open.insert(block.id);
            }
        }
    }

    pub(crate) async fn poll(&mut self, actor: &ActorHandle) -> Result<MirrorPoll, String> {
        let result = self.poll_live(actor).await;
        if !matches!(&result, Ok(MirrorPoll::Unchanged | MirrorPoll::Changed)) {
            self.valid = false;
        }
        result
    }

    async fn poll_live(&mut self, actor: &ActorHandle) -> Result<MirrorPoll, String> {
        let mut budget = DRAIN_LIMIT;
        let initial = self.version();
        if !self.valid || !self.is_current(actor) || !self.drain(&mut budget) {
            return Ok(MirrorPoll::Rehydrate);
        }

        // Even a quiet feed must recheck read admission. Compare rollback to
        // the version before the RPC, not to newer deliveries drained after it.
        let before_probe = self.version();
        let target = actor.get_context_version(self.context()).await.map_err(|e| e.to_string())?;
        if !self.is_current(actor) || target < before_probe || !self.drain(&mut budget) {
            return Ok(MirrorPoll::Rehydrate);
        }
        let deadline = Instant::now() + CATCH_UP_GRACE;
        while self.version() < target {
            if budget == 0 {
                return Ok(MirrorPoll::Rehydrate);
            }
            let Ok(Some(event)) = timeout_at(deadline, self.feed.recv()).await else {
                return Ok(MirrorPoll::Rehydrate);
            };
            budget -= 1;
            if !self.accept(event) {
                return Ok(MirrorPoll::Rehydrate);
            }
        }
        if !self.is_current(actor) || !self.drain(&mut budget) {
            return Ok(MirrorPoll::Rehydrate);
        }

        let mut preview_changed = false;
        if !self.sensitive && !self.open.is_empty() {
            let mut requests = self.text.requests_for(&self.mirror);
            requests.retain(|req| self.open.contains(&req.block_id));
            if !requests.is_empty() {
                // A response may also hit the server's byte limit, so rotate
                // by the number it answered rather than the request count.
                let start = self.text_offset % requests.len();
                requests.rotate_left(start);
                requests.truncate(MAX_TEXT_REQUESTS);
                let revisions = requests.iter().map(|req| {
                    (req.block_id, self.mirror.revision(&req.block_id))
                }).collect();
                let response = actor.read_text(self.context(), requests, 0).await.map_err(|e| e.to_string())?;
                self.text_offset = self.text_offset.wrapping_add(response.slices.len().max(1));
                if !self.is_current(actor) || !self.drain(&mut budget) {
                    return Ok(MirrorPoll::Rehydrate);
                }
                if !self.sensitive {
                    preview_changed = self.apply_preview(response, &revisions);
                }
            }
        }
        Ok(if preview_changed || self.version() != initial { MirrorPoll::Changed } else { MirrorPoll::Unchanged })
    }

    fn is_current(&self, actor: &ActorHandle) -> bool {
        matches!(actor.current_status(), ConnectionStatus::Connected { .. })
            && actor.connection_epoch() == self.epoch
    }

    fn drain(&mut self, budget: &mut usize) -> bool {
        while *budget > 0 {
            match self.feed.try_recv() {
                Ok(event) => {
                    *budget -= 1;
                    if !self.accept(event) { return false; }
                }
                Err(mpsc::error::TryRecvError::Empty) => return true,
                Err(mpsc::error::TryRecvError::Disconnected) => return false,
            }
        }
        false
    }

    fn accept(&mut self, event: FeedEvent) -> bool {
        match event {
            FeedEvent::Changed(delivery) => self.apply_delivery(delivery),
            FeedEvent::Resubscribed | FeedEvent::Terminated { .. } => false,
        }
    }

    fn apply_delivery(&mut self, delivery: ContextDelivery) -> bool {
        let before = self.version();
        let mut inserted_drifts = HashSet::new();
        let mut touched = HashSet::new();
        for event in delivery.events.iter().filter(|event| event.version > before) {
            match &event.change {
                ContextChange::BlockInserted { block, .. } => {
                    touched.insert(block.id);
                    if block.kind == BlockKind::Drift { inserted_drifts.insert(block.id); }
                    self.sensitive |= is_sensitive(block);
                }
                ContextChange::StatusChanged { block_id, .. } | ContextChange::ExcludedChanged { block_id, .. } => {
                    touched.insert(*block_id);
                    // A drift may change visibility and then change back within
                    // one delivery. The final block alone cannot validate it.
                    self.sensitive |= inserted_drifts.contains(block_id)
                        || self.mirror.block(block_id).is_some_and(|block| block.kind == BlockKind::Drift);
                }
                ContextChange::TextReplaced { block_id, .. } => self.text.note_text_replaced(block_id),
                ContextChange::BlockDeleted { block_id } => { touched.insert(*block_id); }
                _ => {}
            }
        }
        if self.mirror.receive(delivery).is_err() { return false; }
        for id in touched {
            if self.mirror.block(&id).is_some_and(previews_text) {
                self.open.insert(id);
            } else {
                self.open.remove(&id);
                self.text.note_block_deleted(&id);
            }
        }
        true
    }

    fn apply_preview(&mut self, mut response: TextReadResponse, revisions: &HashMap<BlockId, u64>) -> bool {
        response.slices.retain(|slice| {
            // readText cannot distinguish Done from Error. Only feed/keyframe
            // status may settle a reply, and the feed also owns final text.
            (slice.missing || !slice.finished) && self.open.contains(&slice.block_id)
                && revisions.get(&slice.block_id) == Some(&self.mirror.revision(&slice.block_id))
        });
        // A full slice can establish a generation without changing the text.
        let changed: HashSet<_> = response.slices.iter().filter(|slice| {
            !slice.missing && if slice.is_append { !slice.text.is_empty() } else {
                self.mirror.block(&slice.block_id).is_some_and(|block| block.content != slice.text)
            }
        }).map(|slice| slice.block_id).collect();
        let (applied, _) = self.text.apply_response(&mut self.mirror, &response);
        // On offset mismatch TextPollState clears that cursor; the next poll
        // requests the full block rather than fetching another context keyframe.
        applied.iter().any(|id| changed.contains(id))
    }
}

fn previews_text(block: &BlockSnapshot) -> bool {
    block.role == Role::Model && !block.excluded && block.kind != BlockKind::Drift
        && matches!(block.status, Status::Running | Status::Waiting)
}

fn is_sensitive(block: &BlockSnapshot) -> bool {
    block.kind == BlockKind::Drift && (block.is_held_drift() || block.excluded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_client::VersionedChange;
    use kaijutsu_types::{BlockSnapshotBuilder, PrincipalId, TextReadSlice};

    fn fixture() -> (TranscriptMirror, BlockId) {
        let context = ContextId::new();
        let id = BlockId::new(context, PrincipalId::new(), 1);
        let block = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::Model).status(Status::Running).content("é").build();
        let mut mirror = ContextMirror::new(context);
        mirror.apply_snapshot(vec![block], 1).unwrap();
        let (_, feed) = mpsc::channel(1);
        (TranscriptMirror::new(mirror, feed, 1), id)
    }

    fn slice(id: BlockId, text: &str, offset: Option<u64>, finished: bool) -> TextReadResponse {
        TextReadResponse { next_poll_ms: 0, slices: vec![TextReadSlice {
            block_id: id, generation: 7, is_append: offset.is_some(), offset: offset.unwrap_or(0),
            len: offset.unwrap_or(0) + text.chars().count() as u64, text: text.into(), finished,
            missing: false, rate: 0.0, last_delta_age_ms: 0,
        }] }
    }

    fn apply(transcript: &mut TranscriptMirror, version: u64, changes: Vec<ContextChange>) -> bool {
        transcript.apply_delivery(ContextDelivery {
            context_id: transcript.context(), version,
            events: changes.into_iter().map(|change| VersionedChange { version, change }).collect(),
        })
    }

    #[test]
    fn preview_advances_at_equal_document_version_and_repairs_offset() {
        let (mut transcript, id) = fixture();
        let revisions = |t: &TranscriptMirror| HashMap::from([(id, t.mirror.revision(&id))]);
        let at = revisions(&transcript);
        assert!(!transcript.apply_preview(slice(id, "é", None, false), &at));
        assert_eq!(transcript.text.requests_for(&transcript.mirror)[0].have, 1);
        // A full slice refreshes the block revision even if the visible text
        // is unchanged. Like poll_live, stamp each new request at issuance.
        assert!(!transcript.apply_preview(slice(id, "世", Some(1), false), &at));
        let at = revisions(&transcript);
        assert!(transcript.apply_preview(slice(id, "世", Some(1), false), &at));
        assert_eq!(transcript.version(), 1);
        assert_eq!(transcript.blocks()[0].content, "é世");
        let at = revisions(&transcript);
        assert!(!transcript.apply_preview(slice(id, "!", Some(3), false), &at));
        assert_eq!(transcript.text.requests_for(&transcript.mirror)[0].generation, 0);
        let at = revisions(&transcript);
        assert!(transcript.apply_preview(slice(id, "é世!", None, false), &at));
        assert_eq!(transcript.blocks()[0].content, "é世!");
    }

    #[test]
    fn finished_or_late_preview_cannot_settle_or_overwrite_error() {
        let (mut transcript, id) = fixture();
        let at = HashMap::from([(id, transcript.mirror.revision(&id))]);
        assert!(!transcript.apply_preview(slice(id, "not final", None, true), &at));
        assert_eq!(transcript.blocks()[0].status, Status::Running);
        assert!(apply(&mut transcript, 2, vec![
            ContextChange::TextReplaced { block_id: id, content: "failure".into() },
        ]));
        assert!(!transcript.apply_preview(slice(id, "late", None, false), &at));
        assert_eq!(transcript.blocks()[0].status, Status::Running);
        assert!(apply(&mut transcript, 3, vec![
            ContextChange::StatusChanged { block_id: id, status: Status::Error },
        ]));
        assert_eq!(transcript.blocks()[0].status, Status::Error);
        assert_eq!(transcript.blocks()[0].content, "failure");
        assert!(transcript.open.is_empty());
    }

    #[test]
    fn drift_visibility_transition_latches_and_rollback_requires_new_feed() {
        let (mut transcript, id) = fixture();
        let drift_id = BlockId::new(transcript.context(), PrincipalId::new(), 2);
        let drift = BlockSnapshotBuilder::new(drift_id, BlockKind::Drift).status(Status::Done).build();
        assert!(apply(&mut transcript, 2, vec![ContextChange::BlockInserted {
            block: Box::new(drift), after_id: Some(id),
        }]));
        assert!(!transcript.requires_authorized_snapshot());
        assert!(apply(&mut transcript, 3, vec![
            ContextChange::ExcludedChanged { block_id: drift_id, excluded: true },
            ContextChange::ExcludedChanged { block_id: drift_id, excluded: false },
        ]));
        assert!(transcript.requires_authorized_snapshot());
        let blocks = transcript.blocks().to_vec();
        assert!(transcript.rebase(blocks.clone(), 2).is_err());
        assert!(transcript.rebase(blocks, 3).is_err());
    }
}
