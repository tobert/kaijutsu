//! `BlockDocument`: per-context collection of blocks with fractional order keys.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::content::{BlockContent, base62_encode_padded, order_key_successor, order_midpoint};
use super::error::BlockDocumentError;
use super::selection::IntervalSet;
use super::Result;
use kaijutsu_types::{
    BlockHeader, BlockId, BlockKind, BlockSnapshot, BlockSnapshotBuilder, ContentType, ContextId,
    DriftKind, InputEdge, MAX_DAG_DEPTH, PrincipalId, Role, Status, TaskStatus, Tick, ToolKind,
};

/// Filter criteria for selective block inclusion during fork (exclusionary).
#[derive(Debug, Clone, Default)]
pub struct ForkBlockFilter {
    pub exclude_kinds: HashSet<String>,
    pub exclude_roles: HashSet<String>,
    /// BlockId keys in `context:agent:seq` format.
    pub exclude_block_ids: HashSet<String>,
    /// Positional keep-set over the order_key-sorted, non-deleted snapshot at fork time.
    /// Forks always exclude `Status::Draft` blocks regardless of filter.
    pub selection: Option<IntervalSet>,
    /// Bulk content to strip from retained blocks (`kj fork --drop`).
    pub drop: Option<super::DropSpec>,
}

impl ForkBlockFilter {
    /// Check if a block snapshot passes this filter (should be included).
    pub fn matches(&self, snap: &BlockSnapshot) -> bool {
        if !self.exclude_kinds.is_empty() {
            let kind_name = format!("{:?}", snap.kind);
            if self.exclude_kinds.contains(&kind_name) {
                return false;
            }
        }
        if !self.exclude_roles.is_empty() {
            let role_name = format!("{:?}", snap.role);
            if self.exclude_roles.contains(&role_name) {
                return false;
            }
        }
        if !self.exclude_block_ids.is_empty() && self.exclude_block_ids.contains(&snap.id.to_key())
        {
            return false;
        }
        true
    }
}

/// Per-context collection of blocks with fractional order keys and Lamport-clock headers.
pub struct BlockDocument {
    context_id: ContextId,
    principal_id: PrincipalId,
    blocks: BTreeMap<BlockId, BlockContent>,
    /// Per-principal next-seq lanes (keyed by principal, not track, since tracks share principals).
    seq_lanes: HashMap<PrincipalId, u64>,
    version: u64,
    /// Monotonic per-context tick stamped on inserted blocks.
    next_tick: i64,
}

impl BlockDocument {
    pub fn new(context_id: ContextId, principal_id: PrincipalId) -> Self {
        Self {
            context_id,
            principal_id,
            blocks: BTreeMap::new(),
            seq_lanes: HashMap::new(),
            version: 0,
            next_tick: 0,
        }
    }

    pub fn context_id(&self) -> ContextId {
        self.context_id
    }

    pub fn principal_id(&self) -> PrincipalId {
        self.principal_id
    }

    pub fn set_principal_id(&mut self, principal_id: PrincipalId) {
        self.principal_id = principal_id;
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn block_count(&self) -> usize {
        self.blocks.values().filter(|b| !b.is_deleted()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.block_count() == 0
    }

    pub fn get_block_snapshot(&self, id: &BlockId) -> Option<BlockSnapshot> {
        self.blocks
            .get(id)
            .filter(|b| !b.is_deleted())
            .map(|b| b.snapshot())
    }

    /// The last live block in document order whose header `pick` accepts.
    ///
    /// Compares headers and order keys in place and copies one block, so a
    /// caller that wants one block does not pay for a snapshot of them all.
    pub fn last_block_where(&self, pick: impl Fn(&BlockHeader) -> bool) -> Option<BlockSnapshot> {
        self.blocks
            .iter()
            .filter(|(_, b)| !b.is_deleted() && pick(b.header()))
            .max_by(|a, b| a.1.order_key().cmp(b.1.order_key()).then(a.0.cmp(b.0)))
            .map(|(_, b)| b.snapshot())
    }

    pub(crate) fn draft_revision(&self, id: &BlockId) -> Option<uuid::Uuid> {
        self.blocks.get(id).filter(|b| !b.is_deleted()).and_then(|b| b.draft_revision())
    }

    /// Copy-cheap header lookup without materializing block text.
    pub fn get_block_header(&self, id: &BlockId) -> Option<BlockHeader> {
        self.blocks
            .get(id)
            .filter(|b| !b.is_deleted())
            .map(|b| *b.header())
    }

    /// Each live block's header and content length, in document order,
    /// without copying any content.
    pub fn outline(&self) -> Vec<(BlockHeader, usize)> {
        self.block_ids_ordered()
            .into_iter()
            .filter_map(|id| Some((self.get_block_header(&id)?, self.block_content_len(&id)?)))
            .collect()
    }

    /// Text lookup without building a full snapshot.
    pub fn block_text(&self, id: &BlockId) -> Option<String> {
        self.blocks
            .get(id)
            .filter(|b| !b.is_deleted())
            .map(|b| b.text())
    }

    /// Content length in characters (not bytes).
    pub fn block_content_len(&self, id: &BlockId) -> Option<usize> {
        self.blocks
            .get(id)
            .filter(|b| !b.is_deleted())
            .map(|b| b.content_len())
    }

    /// Whether a text edit has landed since an ingest transform tagged this block.
    pub fn block_edited_since_ingest(&self, id: &BlockId) -> Option<bool> {
        self.blocks
            .get(id)
            .filter(|b| !b.is_deleted())
            .map(|b| b.edited_since_ingest())
    }

    /// The order key a live block holds.
    pub fn block_order_key(&self, id: &BlockId) -> Option<String> {
        self.blocks
            .get(id)
            .filter(|b| !b.is_deleted())
            .map(|b| b.order_key().to_string())
    }

    /// Tombstoned blocks, in `BlockId` order. A tombstone loaded from rows
    /// keeps only its id; the rest is a placeholder.
    pub fn tombstone_snapshots(&self) -> Vec<BlockSnapshot> {
        self.blocks
            .values()
            .filter(|b| b.is_deleted())
            .map(|b| b.snapshot())
            .collect()
    }

    /// Each principal's next seq: one past the highest seq it has issued here,
    /// counting tombstones.
    pub fn seq_lanes(&self) -> BTreeMap<PrincipalId, u64> {
        self.seq_lanes.iter().map(|(principal, next)| (*principal, *next)).collect()
    }

    /// Get block IDs in document order (sorted by order_key, BlockId tiebreak).
    pub fn block_ids_ordered(&self) -> Vec<BlockId> {
        let mut ordered: Vec<_> = self
            .blocks
            .iter()
            .filter(|(_, b)| !b.is_deleted())
            .map(|(id, b)| (b.order_key().to_string(), *id))
            .collect();
        ordered.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        ordered.into_iter().map(|(_, id)| id).collect()
    }

    /// Statuses in document order without materializing block text (excludes command-diff blocks).
    pub fn statuses_ordered(&self) -> Vec<Status> {
        let mut ordered: Vec<_> = self
            .blocks
            .iter()
            .filter_map(|(id, block)| {
                let header = block.header();
                (!block.is_deleted() && header.command_diff_parent().is_none())
                    .then(|| (block.order_key().to_string(), *id, header.status))
            })
            .collect();
        ordered.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        ordered.into_iter().map(|(_, _, status)| status).collect()
    }

    /// Maximum `Tick` over live blocks (O(N), no sort or snapshot allocation).
    pub fn max_tick(&self) -> Option<Tick> {
        self.blocks
            .values()
            .filter(|b| !b.is_deleted())
            .filter_map(|b| b.tick())
            .max()
    }

    /// Get blocks in document order as snapshots.
    pub fn blocks_ordered(&self) -> Vec<BlockSnapshot> {
        self.block_ids_ordered()
            .into_iter()
            .filter_map(|id| self.get_block_snapshot(&id))
            .collect()
    }

    /// Visit blocks after `anchor` in document order, materializing each
    /// snapshot only as it is visited; `f` returns `false` to stop. Visits
    /// nothing if `anchor` is not a live block.
    pub fn for_each_after(&self, anchor: &BlockId, mut f: impl FnMut(&BlockSnapshot) -> bool) {
        let ids = self.block_ids_ordered();
        let Some(pos) = ids.iter().position(|id| id == anchor) else {
            return;
        };
        for id in &ids[pos + 1..] {
            if let Some(snapshot) = self.get_block_snapshot(id)
                && !f(&snapshot)
            {
                return;
            }
        }
    }

    /// Get full text content (concatenation of all blocks).
    pub fn full_text(&self) -> String {
        self.blocks_ordered()
            .into_iter()
            .map(|b| b.content)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    // =========================================================================
    // DAG Operations
    // =========================================================================

    /// Get children of a block (blocks with this block as parent).
    pub fn get_children(&self, parent_id: &BlockId) -> Vec<BlockId> {
        self.blocks
            .iter()
            .filter(|(_, b)| !b.is_deleted() && b.header().parent_id.as_ref() == Some(parent_id))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Get ancestors of a block (walk up the parent chain).
    pub fn get_ancestors(&self, id: &BlockId) -> Vec<BlockId> {
        let mut ancestors = Vec::new();
        let mut current_id = self.blocks.get(id).and_then(|b| b.header().parent_id);

        while let Some(pid) = current_id {
            if ancestors.len() >= MAX_DAG_DEPTH {
                tracing::warn!("get_ancestors() hit MAX_DAG_DEPTH ({MAX_DAG_DEPTH}), truncating");
                break;
            }
            ancestors.push(pid);
            current_id = self.blocks.get(&pid).and_then(|b| b.header().parent_id);
        }

        ancestors
    }

    /// Get root blocks (blocks with no parent).
    pub fn get_roots(&self) -> Vec<BlockId> {
        self.blocks
            .iter()
            .filter(|(_, b)| !b.is_deleted() && b.header().parent_id.is_none())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Get the depth of a block in the DAG (0 for roots).
    pub fn get_depth(&self, id: &BlockId) -> usize {
        self.get_ancestors(id).len()
    }

    // Block ID generation

    fn new_block_id(&mut self) -> BlockId {
        let principal = self.principal_id;
        let seq = self.seq_lanes.entry(principal).or_insert(0);
        let id = BlockId::new(self.context_id, principal, *seq);
        *seq += 1;
        id
    }

    /// Reserve a fresh `BlockId` under `principal` without inserting.
    /// Gaps from failed inserts are benign; do not reuse reserved seqs.
    pub fn reserve_block_id(&mut self, principal: PrincipalId) -> BlockId {
        let seq = self.seq_lanes.entry(principal).or_insert(0);
        let id = BlockId::new(self.context_id, principal, *seq);
        *seq += 1;
        id
    }

    pub fn next_seq_for(&self, principal: PrincipalId) -> u64 {
        self.seq_lanes.get(&principal).copied().unwrap_or(0)
    }

    /// Advance `principal`'s seq lane to at least `seq + 1` (live and tombstoned blocks alike).
    fn observe_seq(&mut self, principal: PrincipalId, seq: u64) {
        let lane = self.seq_lanes.entry(principal).or_insert(0);
        *lane = (*lane).max(seq + 1);
    }

    // Order key calculation

    /// 4-char base62 suffix excluding `'0'` (keys ending in `'0'` have no midpoint below them).
    fn agent_order_suffix(&self) -> String {
        let bytes = self.principal_id.as_bytes();
        // Bytes 10..14 are the random portion of UUIDv7.
        bytes[10..14]
            .iter()
            .map(|&b| super::content::BASE62[1 + (b as usize) % 61] as char)
            .collect()
    }

    /// Fixed-width base62 key for the first block of an empty document.
    fn order_key_for_tick(&self, tick: i64) -> String {
        format!("V{}{}", base62_encode_padded(tick, 11), self.agent_order_suffix())
    }

    fn next_position(&mut self, after: Option<&BlockId>) -> (Option<Tick>, String) {
        let tick = self.next_tick;
        self.next_tick += 1;
        let order_key = self.calc_order_key(after, Some(tick));
        (Some(Tick::new(tick)), order_key)
    }

    /// Compute an `order_key` after `after`. Appends with `tick = Some` derive from
    /// the predecessor's key via `order_key_successor`; `tick = None` is used for
    /// `move_block`.
    fn calc_order_key(&self, after: Option<&BlockId>, tick: Option<i64>) -> String {
        let ordered = self.block_ids_ordered();
        let suffix = self.agent_order_suffix();

        let base = match after {
            None => {
                if let Some(t) = tick {
                    return match ordered.last() {
                        None => self.order_key_for_tick(t),
                        Some(last) => {
                            let last_key = self.blocks[last].order_key();
                            let new_key = order_key_successor(last_key, &suffix);
                            debug_assert!(new_key.as_str() > last_key);
                            new_key
                        }
                    };
                }
                if ordered.is_empty() {
                    "V".to_string()
                } else {
                    let first_key = self.blocks[&ordered[0]].order_key();
                    order_midpoint("", first_key)
                }
            }
            Some(after_id) => {
                let after_idx = ordered.iter().position(|id| id == after_id);
                match after_idx {
                    Some(idx) => {
                        let after_key = self.blocks[&ordered[idx]].order_key().to_string();
                        if idx + 1 < ordered.len() {
                            let next_key = self.blocks[&ordered[idx + 1]].order_key();
                            order_midpoint(&after_key, next_key)
                        } else {
                            if tick.is_some() {
                                let new_key = order_key_successor(&after_key, &suffix);
                                debug_assert!(new_key > after_key);
                                return new_key;
                            }
                            format!("{after_key}V")
                        }
                    }
                    None => {
                        tracing::warn!(
                            after_id = %after_id.to_key(),
                            total_blocks = ordered.len(),
                            "calc_order_key: after_id not found in ordered list, appending to end"
                        );
                        if let Some(last) = ordered.last() {
                            let last_key = self.blocks[last].order_key().to_string();
                            if tick.is_some() {
                                let new_key = order_key_successor(&last_key, &suffix);
                                debug_assert!(new_key > last_key);
                                return new_key;
                            }
                            format!("{last_key}V")
                        } else {
                            if let Some(t) = tick {
                                return self.order_key_for_tick(t);
                            }
                            "V".to_string()
                        }
                    }
                }
            }
        };

        format!("{base}{suffix}")
    }

    // =========================================================================
    // Block Operations
    // =========================================================================

    /// Insert a new block.
    ///
    /// Author is implicit — derived from `self.principal_id` via the BlockId.
    // Constructor-shaped: each argument is a distinct block field, mirroring
    // the wire snapshot. A builder would change the public API for no
    // behavioral gain.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_block(
        &mut self,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        role: Role,
        kind: BlockKind,
        content: impl Into<String>,
        status: Status,
        content_type: ContentType,
    ) -> Result<BlockId> {
        let id = self.new_block_id();
        let content_str = content.into();

        // Validate references
        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }
        if let Some(pid) = parent_id
            && (!self.blocks.contains_key(pid) || self.blocks[pid].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*pid));
        }

        let (block_tick, order_key) = self.next_position(after);
        let now = now_millis();
        let header = BlockHeader {
            id,
            parent_id: parent_id.copied(),
            role,
            kind,
            status,
            collapsed: false,
            ephemeral: false,
            excluded: false,
            created_at: now,
            updated_at: now,
            tool_kind: None,
            exit_code: None,
            is_error: false,
            content_type,
            task_status: TaskStatus::default(),
        };

        let block =
            BlockContent::with_content(header, &content_str, self.principal_id, order_key, block_tick);
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert a tool call block.
    pub fn insert_tool_call(
        &mut self,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        tool_name: impl Into<String>,
        tool_input: serde_json::Value,
        tool_kind: Option<ToolKind>,
        role: Option<Role>,
    ) -> Result<BlockId> {
        let id = self.new_block_id();
        let input_json = serde_json::to_string_pretty(&tool_input)
            .map_err(|e| BlockDocumentError::Serialization(e.to_string()))?;

        // Validate references
        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }
        if let Some(pid) = parent_id
            && (!self.blocks.contains_key(pid) || self.blocks[pid].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*pid));
        }

        let (block_tick, order_key) = self.next_position(after);
        let now = now_millis();
        let header = BlockHeader {
            id,
            parent_id: parent_id.copied(),
            role: role.unwrap_or(Role::Model),
            kind: BlockKind::ToolCall,
            status: Status::Running,
            collapsed: false,
            ephemeral: false,
            excluded: false,
            created_at: now,
            updated_at: now,
            tool_kind,
            exit_code: None,
            is_error: false,
            content_type: ContentType::Plain,
            task_status: TaskStatus::default(),
        };

        let mut block =
            BlockContent::with_content(header, &input_json, self.principal_id, order_key, block_tick);
        block.set_tool_name(Some(tool_name.into()));
        block.set_tool_input(Some(input_json));
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert a tool result block.
    pub fn insert_tool_result_block(
        &mut self,
        tool_call_id: &BlockId,
        after: Option<&BlockId>,
        content: impl Into<String>,
        is_error: bool,
        exit_code: Option<i32>,
        tool_kind: Option<ToolKind>,
    ) -> Result<BlockId> {
        let id = self.new_block_id();
        let after = after.or(Some(tool_call_id));

        // Validate tool call exists
        if !self.blocks.contains_key(tool_call_id) || self.blocks[tool_call_id].is_deleted() {
            return Err(BlockDocumentError::InvalidReference(*tool_call_id));
        }
        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }

        let (block_tick, order_key) = self.next_position(after);
        let now = now_millis();
        let header = BlockHeader {
            id,
            parent_id: Some(*tool_call_id),
            role: Role::Tool,
            kind: BlockKind::ToolResult,
            status: if is_error {
                Status::Error
            } else {
                Status::Done
            },
            collapsed: false,
            ephemeral: false,
            excluded: false,
            created_at: now,
            updated_at: now,
            tool_kind,
            exit_code,
            is_error,
            content_type: ContentType::Plain,
            task_status: TaskStatus::default(),
        };

        let mut block =
            BlockContent::with_content(header, &content.into(), self.principal_id, order_key, block_tick);
        block.set_tool_call_id(Some(*tool_call_id));
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert a drift block.
    pub fn insert_drift_block(
        &mut self,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        content: impl Into<String>,
        source_context: ContextId,
        source_model: Option<String>,
        drift_kind: DriftKind,
    ) -> Result<BlockId> {
        let id = self.new_block_id();

        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }
        if let Some(pid) = parent_id
            && (!self.blocks.contains_key(pid) || self.blocks[pid].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*pid));
        }

        let (block_tick, order_key) = self.next_position(after);

        let snap = BlockSnapshot::drift(
            id,
            parent_id.copied(),
            content,
            source_context,
            source_model,
            drift_kind,
        );
        let mut block = BlockContent::from_snapshot(&snap, self.principal_id, order_key);
        if let Some(t) = block_tick {
            block.set_tick(t);
        }
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert a file block.
    pub fn insert_file_block(
        &mut self,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        file_path: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<BlockId> {
        let id = self.new_block_id();

        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }
        if let Some(pid) = parent_id
            && (!self.blocks.contains_key(pid) || self.blocks[pid].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*pid));
        }

        let (block_tick, order_key) = self.next_position(after);
        let snap = BlockSnapshot::file(id, parent_id.copied(), file_path, content);
        let mut block = BlockContent::from_snapshot(&snap, self.principal_id, order_key);
        if let Some(t) = block_tick {
            block.set_tick(t);
        }
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert an error block attached to a parent.
    pub fn insert_error_block(
        &mut self,
        parent_id: &BlockId,
        after: Option<&BlockId>,
        payload: &kaijutsu_types::ErrorPayload,
        summary: impl Into<String>,
    ) -> Result<BlockId> {
        let id = self.new_block_id();

        if !self.blocks.contains_key(parent_id) || self.blocks[parent_id].is_deleted() {
            return Err(BlockDocumentError::InvalidReference(*parent_id));
        }
        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }

        let (block_tick, order_key) = self.next_position(after);
        let snap =
            BlockSnapshot::error_for(id, *parent_id, payload.clone(), summary);
        let mut block = BlockContent::from_snapshot(&snap, self.principal_id, order_key);
        if let Some(t) = block_tick {
            block.set_tick(t);
        }
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert a notification block (broker-emitted tool/log event).
    ///
    /// `parent_id` is typically `None` — notifications are root-level events.
    /// Callers may pass a parent when the notification is about a specific
    /// block (e.g. a failed tool call).
    pub fn insert_notification_block(
        &mut self,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        payload: &kaijutsu_types::NotificationPayload,
        summary: impl Into<String>,
    ) -> Result<BlockId> {
        let id = self.new_block_id();

        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }
        if let Some(pid) = parent_id
            && (!self.blocks.contains_key(pid) || self.blocks[pid].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*pid));
        }

        let (block_tick, order_key) = self.next_position(after);
        let snap = BlockSnapshot::notification_block(
            id,
            parent_id.copied(),
            payload.clone(),
            summary,
        );
        let mut block = BlockContent::from_snapshot(&snap, self.principal_id, order_key);
        if let Some(t) = block_tick {
            block.set_tick(t);
        }
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert a resource block (MCP resource read-through — Phase 3, D-43).
    ///
    /// `parent_id` is `None` for the initial read (root block) and `Some(root)`
    /// for subscription-update children emitted by the broker on
    /// `ServerNotification::ResourceUpdated` flush. Callers are responsible for
    /// keeping `payload.parent_resource_block_id` in sync with `parent_id`.
    pub fn insert_resource_block(
        &mut self,
        parent_id: Option<&BlockId>,
        after: Option<&BlockId>,
        payload: &kaijutsu_types::ResourcePayload,
        summary: impl Into<String>,
    ) -> Result<BlockId> {
        let id = self.new_block_id();

        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }
        if let Some(pid) = parent_id
            && (!self.blocks.contains_key(pid) || self.blocks[pid].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*pid));
        }

        let (block_tick, order_key) = self.next_position(after);
        let snap = BlockSnapshot::resource_block(
            id,
            parent_id.copied(),
            payload.clone(),
            summary,
        );
        let mut block = BlockContent::from_snapshot(&snap, self.principal_id, order_key);
        if let Some(t) = block_tick {
            block.set_tick(t);
        }
        self.blocks.insert(id, block);
        self.version += 1;
        Ok(id)
    }

    /// Insert a block from a complete snapshot (for remote sync / restore).
    pub fn insert_from_snapshot(
        &mut self,
        snapshot: BlockSnapshot,
        after: Option<&BlockId>,
    ) -> Result<BlockId> {
        let block_id = snapshot.id;
        self.observe_seq(snapshot.id.principal_id, snapshot.id.seq);

        if self.blocks.contains_key(&block_id) {
            return Err(BlockDocumentError::DuplicateBlock(block_id));
        }

        if let Some(snap_tick) = snapshot.tick {
            let pred_tick = match after {
                Some(after_id) => self.blocks.get(after_id).and_then(|b| b.tick()),
                None => self
                    .block_ids_ordered()
                    .last()
                    .and_then(|id| self.blocks.get(id))
                    .and_then(|b| b.tick()),
            };
            if let Some(pred_tick) = pred_tick
                && snap_tick.get() < pred_tick.get()
            {
                tracing::warn!(
                    block_id = %block_id.to_key(),
                    snap_tick = snap_tick.get(),
                    pred_tick = pred_tick.get(),
                    "insert_from_snapshot: tick regresses below predecessor — upstream seeding bug"
                );
            }
        }
        // Keep `next_tick` above inserted ticks so later ordinary appends don't regress.
        if let Some(snap_tick) = snapshot.tick {
            self.next_tick = self.next_tick.max(snap_tick.get() + 1);
        }
        let order_key = self.calc_order_key(after, snapshot.tick.map(|t| t.get()));
        let block = BlockContent::from_snapshot(&snapshot, self.principal_id, order_key);
        self.blocks.insert(block_id, block);
        self.version += 1;
        Ok(block_id)
    }

    /// Delete a block (tombstone — preserves DAG integrity).
    pub fn delete_block(&mut self, id: &BlockId) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.mark_deleted();
        self.version += 1;
        Ok(())
    }

    // =========================================================================
    // Content Mutation
    // =========================================================================

    /// Edit text within a block.
    pub fn edit_text(
        &mut self,
        id: &BlockId,
        pos: usize,
        insert: &str,
        delete: usize,
    ) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;

        let len = block.content_len();
        if pos > len {
            return Err(BlockDocumentError::PositionOutOfBounds { pos, len });
        }
        // `pos` and `delete` come from clients; an overflowing sum is out of bounds.
        if pos.checked_add(delete).is_none_or(|end| end > len) {
            return Err(BlockDocumentError::PositionOutOfBounds {
                pos: pos.saturating_add(delete),
                len,
            });
        }

        block.edit_text(pos, insert, delete);
        self.version += 1;
        Ok(())
    }

    /// Append text to a block.
    pub fn append_text(&mut self, id: &BlockId, text: &str) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.append_text(text);
        self.version += 1;
        Ok(())
    }

    /// Set the status of a block.
    pub fn set_status(&mut self, id: &BlockId, status: Status) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_status(status);
        self.version += 1;
        Ok(())
    }

    /// Set a tool result's status and provider-visible error flag together.
    pub fn set_tool_result_state(&mut self, id: &BlockId, status: Status, is_error: bool) -> Result<()> {
        let block = self.blocks.get_mut(id)
            .filter(|block| !block.is_deleted() && block.header().kind == BlockKind::ToolResult)
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        let mut header = *block.header();
        header.status = status;
        header.is_error = is_error;
        header.updated_at = now_millis();
        block.replace_header(header);
        self.version += 1;
        Ok(())
    }

    /// Set collapsed state.
    pub fn set_collapsed(&mut self, id: &BlockId, collapsed: bool) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_collapsed(collapsed);
        self.version += 1;
        Ok(())
    }

    /// Set structured output data on a block.
    pub fn set_output(
        &mut self,
        id: &BlockId,
        output: Option<kaijutsu_types::OutputData>,
    ) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_output(output);
        self.version += 1;
        Ok(())
    }

    /// Replace a tool result's stderr, stored separately from stdout. The
    /// block store publishes the value through metadata and snapshots.
    pub fn set_stderr(&mut self, id: &BlockId, stderr: Option<String>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_stderr(stderr);
        self.version += 1;
        Ok(())
    }

    /// Set the LLM-assigned tool invocation ID on a block.
    pub fn set_tool_use_id(&mut self, id: &BlockId, tool_use_id: Option<String>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_tool_use_id(tool_use_id);
        self.version += 1;
        Ok(())
    }

    /// Set the reasoning-continuity token on a block (Thinking blocks).
    /// Write-once at `ThinkingEnd`; replicated via snapshot. See
    /// [`kaijutsu_types::BlockSnapshot::signature`].
    pub fn set_signature(&mut self, id: &BlockId, signature: Option<String>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_signature(signature);
        self.version += 1;
        Ok(())
    }

    /// Replace a block's styled spans and provenance tag (snapshot-only fields).
    pub fn set_style_spans(
        &mut self,
        id: &BlockId,
        spans: Vec<kaijutsu_types::StyleSpan>,
        provenance: Option<kaijutsu_types::ProvenanceTag>,
    ) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_style_spans(spans, provenance)?;
        self.version += 1;
        Ok(())
    }

    /// Set the content type on a block.
    pub fn set_content_type(&mut self, id: &BlockId, content_type: ContentType) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_content_type(content_type);
        self.version += 1;
        Ok(())
    }

    /// Set the task lifecycle status on a block. Meaningful only on
    /// `BlockKind::Task` blocks.
    pub fn set_task_status(&mut self, id: &BlockId, status: TaskStatus) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_task_status(status);
        self.version += 1;
        Ok(())
    }

    /// Set the kernel-derived summary on a block. Meaningful only on
    /// `Thinking` blocks; display only, never read by hydration.
    pub fn set_summary(&mut self, id: &BlockId, summary: String) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_summary(summary);
        self.version += 1;
        Ok(())
    }

    /// Set the player's edge on a block (see
    /// [`kaijutsu_types::BlockSnapshot::edge_block`]). Write-once at draft
    /// promotion; `None` stores no edge. The kernel does not validate that
    /// `edge.block` names a real block in this context — the client is the
    /// authority on what it showed.
    pub fn set_edge(&mut self, id: &BlockId, edge: Option<InputEdge>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_edge(edge);
        self.version += 1;
        Ok(())
    }

    /// Set the exact text a model turn sent for a ToolResult block (see
    /// [`kaijutsu_types::BlockSnapshot::model_content`]); `None` clears it.
    pub fn set_model_content(&mut self, id: &BlockId, sent: Option<String>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_model_content(sent);
        self.version += 1;
        Ok(())
    }

    /// Set the provider's own record of a block (see
    /// [`kaijutsu_types::BlockSnapshot::provider_payload`]); `None` clears it.
    pub fn set_provider_payload(&mut self, id: &BlockId, payload: Option<String>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_provider_payload(payload);
        self.version += 1;
        Ok(())
    }

    /// Set the shell envelope record on a ToolResult block (see
    /// [`kaijutsu_types::BlockSnapshot::shell_envelope`]); `None` clears it.
    pub fn set_shell_envelope(&mut self, id: &BlockId, envelope: Option<String>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_shell_envelope(envelope);
        self.version += 1;
        Ok(())
    }

    /// Set the exit_code on a ToolResult block. The shell execution path
    /// calls this after the underlying command finishes, capturing the real
    /// exit code instead of truncating to the binary Done/Error status.
    pub fn set_exit_code(&mut self, id: &BlockId, exit_code: Option<i32>) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_exit_code(exit_code);
        self.version += 1;
        Ok(())
    }

    /// Set the ephemeral flag on a block.
    pub fn set_ephemeral(&mut self, id: &BlockId, ephemeral: bool) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_ephemeral(ephemeral);
        self.version += 1;
        Ok(())
    }

    /// Set the excluded flag on a block (user-curated exclusion during staging).
    pub fn set_excluded(&mut self, id: &BlockId, excluded: bool) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.set_excluded(excluded);
        self.version += 1;
        Ok(())
    }

    pub(crate) fn mark_insert(&mut self, id: &BlockId, mark: super::InsertMark) -> Result<()> {
        let block = self
            .blocks
            .get_mut(id)
            .filter(|b| !b.is_deleted())
            .ok_or(BlockDocumentError::BlockNotFound(*id))?;
        block.mark_insert(mark);
        Ok(())
    }

    /// Move a block to a new position.
    pub fn move_block(&mut self, id: &BlockId, after: Option<&BlockId>) -> Result<()> {
        if !self.blocks.contains_key(id) || self.blocks[id].is_deleted() {
            return Err(BlockDocumentError::BlockNotFound(*id));
        }
        if let Some(after_id) = after
            && (!self.blocks.contains_key(after_id) || self.blocks[after_id].is_deleted())
        {
            return Err(BlockDocumentError::InvalidReference(*after_id));
        }

        // Reorder keeps the block's original tick; only its order_key moves.
        let order_key = self.calc_order_key(after, None);
        self.blocks.get_mut(id).unwrap().set_order_key(order_key);
        self.version += 1;
        Ok(())
    }

    /// Give several blocks new order keys at once. Every block must exist and
    /// be live; nothing changes unless all do. The caller chooses keys that
    /// produce the order it wants (`order_repair`).
    pub fn set_order_keys(&mut self, keys: &[(BlockId, String)]) -> Result<()> {
        if let Some((id, _)) = keys.iter().find(|(id, _)| self.blocks.get(id).is_none_or(|b| b.is_deleted())) {
            return Err(BlockDocumentError::BlockNotFound(*id));
        }
        for (id, key) in keys {
            self.blocks.get_mut(id).expect("checked above").set_order_key(key.clone());
        }
        self.version += 1;
        Ok(())
    }

    // Fork

    fn remap_edge(
        edge_block: Option<BlockId>,
        edge_shown: Option<u64>,
        new_context_id: ContextId,
        edge_target_copied: bool,
    ) -> (Option<BlockId>, Option<u64>) {
        match edge_block.filter(|_| edge_target_copied) {
            Some(id) => (
                Some(BlockId::new(new_context_id, id.principal_id, id.seq)),
                edge_shown,
            ),
            None => (None, None),
        }
    }

    /// Log the unsent draft a fork leaves with its parent: ids, principal,
    /// length and a short content hash, never the text.
    fn log_draft_left_behind(&self, new_context_id: ContextId, block: &BlockContent) {
        use sha2::{Digest, Sha256};
        let text = block.text();
        let digest = Sha256::digest(text.as_bytes());
        let hash: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
        let id = block.header().id;
        tracing::warn!(
            parent_context = %self.context_id,
            child_context = %new_context_id,
            principal = %id.principal_id,
            block_id = %id.to_key(),
            chars = text.chars().count(),
            content_hash = %hash,
            "fork left an unsent draft with its parent"
        );
    }

    /// Fork the store, creating a copy with a new context ID.
    ///
    /// Each block gets a fresh copy of its current text. This is
    /// intentional: forks are isolated explorations. Content that "merges
    /// back" travels via drift blocks, never a text merge.
    pub fn fork(&self, new_context_id: ContextId, new_principal_id: PrincipalId) -> Self {
        self.fork_filtered(new_context_id, new_principal_id, u64::MAX, &ForkBlockFilter::default())
    }

    /// Fork the store with block filtering, excluding blocks with `created_at` after `before_timestamp` (wall-clock millis).
    ///
    /// Excludes blocks created after `before_timestamp` and filters via `ForkBlockFilter`.
    /// Blocks that don't pass the filter (positional `selection` and/or the
    /// predicate excludes) are left out of the fork.
    pub fn fork_filtered(
        &self,
        new_context_id: ContextId,
        new_principal_id: PrincipalId,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
    ) -> Self {
        self.fork_filtered_reporting(new_context_id, new_principal_id, before_timestamp, filter).0
    }

    /// Select and slim snapshots before remapping their identities. An estimate
    /// uses the same selection without constructing a successor or logging drafts.
    fn select_fork_blocks(
        &self,
        new_context_id: Option<ContextId>,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
        cas: Option<&kaijutsu_cas::FileStore>,
    ) -> (Vec<(&BlockContent, BlockSnapshot)>, super::DropReport) {
        let mut report = super::DropReport::default();

        // Sort in document order (order_key, BlockId tiebreak) before positional indexing.
        let mut universe: Vec<(&BlockId, &BlockContent)> = self
            .blocks
            .iter()
            .filter(|(_, b)| !b.is_deleted() && b.header().created_at <= before_timestamp)
            .collect();
        universe.sort_by(|(ia, a), (ib, b)| a.order_key().cmp(b.order_key()).then_with(|| ia.cmp(ib)));

        // A drop keeps thinking after the last person's text: that turn may
        // still be an open tool loop, whose next request must send its signed
        // thinking back.
        let last_turn_start = universe
            .iter()
            .rposition(|(_, b)| {
                let h = b.header();
                h.role == Role::User && h.kind == BlockKind::Text && h.status != Status::Draft
            });

        // Survivors, kept in document order: drop positions outside the resolved
        // selection (if any), then drop blocks the predicate excludes
        // (kind/role/id). Both are subtractions and compose.
        let mut passing: Vec<(&BlockContent, BlockSnapshot)> = Vec::new();
        for (pos, (_id, block)) in universe.iter().enumerate() {
            // Checked before the selection and predicate so every draft in the
            // universe logs once, whatever else would have dropped it. `pos`
            // is the universe index either way, so interval positions still
            // address the same log the caller resolved them against.
            if block.header().status == Status::Draft {
                if let Some(id) = new_context_id {
                    self.log_draft_left_behind(id, block);
                }
                continue;
            }
            if let Some(sel) = &filter.selection
                && !sel.contains_position(pos)
            {
                continue;
            }
            let mut snap = block.snapshot();
            if !filter.matches(&snap) {
                continue;
            }
            if let Some(drop) = &filter.drop {
                let in_last_turn = last_turn_start.is_none_or(|start| pos > start);
                if drop.drops_block(&snap) {
                    if super::slim::is_media(&snap) {
                        report.images += 1;
                        if !super::slim::stub_media(&mut snap, cas) {
                            continue;
                        }
                    } else if !in_last_turn {
                        report.thinking += 1;
                        continue;
                    }
                } else if snap.kind == BlockKind::ToolResult {
                    let call_name = snap.tool_call_id.and_then(|id| self.blocks.get(&id)).and_then(BlockContent::tool_name);
                    if drop.slims_result_of(call_name) {
                        let source_key = snap.id.to_key();
                        if let Some(saved) = super::slim::slim_tool_result(&mut snap, drop.limit, &source_key) {
                            report.tool_results += 1;
                            report.bytes += saved;
                        }
                    }
                }
            }
            passing.push((*block, snap));
        }
        (passing, report)
    }

    pub(crate) fn preview_fork_blocks(
        &self,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
        cas: &kaijutsu_cas::FileStore,
    ) -> Vec<BlockSnapshot> {
        self.select_fork_blocks(None, before_timestamp, filter, Some(cas)).0
            .into_iter().map(|(_, snap)| snap).collect()
    }

    /// [`Self::fork_filtered`], also reporting what `filter.drop` dropped.
    pub fn fork_filtered_reporting(
        &self,
        new_context_id: ContextId,
        new_principal_id: PrincipalId,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
    ) -> (Self, super::DropReport) {
        self.fork_filtered_with_media(new_context_id, new_principal_id, before_timestamp, filter, None)
    }

    pub(crate) fn fork_filtered_with_media(
        &self,
        new_context_id: ContextId,
        new_principal_id: PrincipalId,
        before_timestamp: u64,
        filter: &ForkBlockFilter,
        cas: Option<&kaijutsu_cas::FileStore>,
    ) -> (Self, super::DropReport) {
        let (passing, report) = self.select_fork_blocks(Some(new_context_id), before_timestamp, filter, cas);
        let mut forked = Self::new(new_context_id, new_principal_id);
        let passing_ids: HashSet<BlockId> = passing.iter().map(|(_, snap)| snap.id).collect();

        for (block, snap) in passing {
            let new_id = BlockId::new(new_context_id, snap.id.principal_id, snap.id.seq);
            let new_parent_id = snap
                .parent_id
                .filter(|parent_id| passing_ids.contains(parent_id))
                .map(|pid| BlockId::new(new_context_id, pid.principal_id, pid.seq));
            let new_tool_call_id = snap
                .tool_call_id
                .filter(|tool_call_id| passing_ids.contains(tool_call_id))
                .map(|tcid| BlockId::new(new_context_id, tcid.principal_id, tcid.seq));
            let edge_target_copied = snap.edge_block.is_some_and(|id| passing_ids.contains(&id));
            let (new_edge_block, new_edge_shown) =
                Self::remap_edge(snap.edge_block, snap.edge_shown, new_context_id, edge_target_copied);

            // Seed all copied principals' seq lanes and advance `next_tick` for continuity.
            forked.observe_seq(snap.id.principal_id, snap.id.seq);
            if let Some(t) = snap.tick {
                forked.next_tick = forked.next_tick.max(t.get() + 1);
            }

            let mut remapped = snap;
            remapped.id = new_id;
            remapped.parent_id = new_parent_id;
            remapped.tool_call_id = new_tool_call_id;
            remapped.edge_block = new_edge_block;
            remapped.edge_shown = new_edge_shown;

            let order_key = block.order_key().to_string();
            let content = BlockContent::from_snapshot(&remapped, new_principal_id, order_key);
            forked.blocks.insert(new_id, content);
        }

        forked.version = 1;
        (forked, report)
    }

    // Restore

    /// Build a document directly from normalized SQL rows (`blocks`,
    /// `block_chunks`, `block_payloads`), preserving each row's exact
    /// `order_key`, tombstones, and per-principal next sequence number.
    pub(crate) fn from_block_rows(
        context_id: ContextId,
        principal_id: PrincipalId,
        live: Vec<BlockSnapshot>,
        tombstones: Vec<BlockId>,
        lanes: &std::collections::BTreeMap<PrincipalId, u64>,
        version: u64,
    ) -> Result<Self> {
        let mut store = Self::new(context_id, principal_id);
        for block_snap in &live {
            store.observe_seq(block_snap.id.principal_id, block_snap.id.seq);
            let content = BlockContent::from_snapshot(block_snap, principal_id, String::new());
            store.blocks.insert(block_snap.id, content);
        }
        for id in tombstones {
            store.observe_seq(id.principal_id, id.seq);
            if !store.blocks.contains_key(&id) {
                let snap = BlockSnapshotBuilder::new(id, BlockKind::Text).build();
                let mut block = BlockContent::from_snapshot(&snap, principal_id, "Z".to_string());
                block.mark_deleted();
                store.blocks.insert(id, block);
            }
        }
        for (principal, next_seq) in lanes {
            if let Some(last) = next_seq.checked_sub(1) {
                store.observe_seq(*principal, last);
            }
        }
        // Preserve each row's exact `order_key` and `tick` (including `None` on
        // legacy un-ticked blocks); only advance `next_tick` past present ticks.
        store.next_tick = store
            .blocks
            .values()
            .filter(|b| !b.is_deleted())
            .filter_map(|b| b.tick())
            .map(|t| t.get())
            .max()
            .map(|m| m + 1)
            .unwrap_or(0);
        store.version = version;
        Ok(store)
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Character-indexed text edit (`pos: None` means append at current block length).
#[derive(Clone, Debug)]
pub struct TextEdit {
    pub pos: Option<usize>,
    pub insert: String,
    pub delete: usize,
}

/// What one mutation changed, so its block rows can be written.
#[derive(Clone, Debug)]
pub struct SyncPayload {
    pub block_ops: Vec<(BlockId, TextEdit)>,
    pub new_blocks: Vec<BlockSnapshot>,
    pub updated_headers: Vec<BlockHeader>,
    pub deleted_blocks: Vec<BlockId>,
    /// Full post-mutation snapshots for fields not on `BlockHeader`.
    pub updated_snapshots: Vec<BlockSnapshot>,
}

impl SyncPayload {
    /// Check if this payload contains no operations.
    pub fn is_empty(&self) -> bool {
        self.block_ops.is_empty()
            && self.new_blocks.is_empty()
            && self.updated_headers.is_empty()
            && self.deleted_blocks.is_empty()
            && self.updated_snapshots.is_empty()
    }

    /// A payload carrying exactly one freshly-created block.
    pub fn from_new_block(snapshot: BlockSnapshot) -> Self {
        Self {
            block_ops: Vec::new(),
            new_blocks: vec![snapshot],
            updated_headers: Vec::new(),
            deleted_blocks: Vec::new(),
            updated_snapshots: Vec::new(),
        }
    }

    /// A payload carrying exactly one updated header (a metadata-only
    /// mutation — status, collapsed, excluded, etc.).
    pub fn from_updated_header(header: BlockHeader) -> Self {
        Self {
            block_ops: Vec::new(),
            new_blocks: Vec::new(),
            updated_headers: vec![header],
            deleted_blocks: Vec::new(),
            updated_snapshots: Vec::new(),
        }
    }

    /// A payload carrying exactly one known block's full post-mutation
    /// snapshot — for a mutation (`set_stderr`, `set_signature`,
    /// `set_summary`, `set_output`, `set_tool_use_id`, `move_block`) that
    /// changed a field living on `BlockSnapshot` but not `BlockHeader`, so
    /// `from_updated_header` alone can't carry it to the rows. See the
    /// doc on `updated_snapshots`.
    pub fn from_updated_snapshot(snapshot: BlockSnapshot) -> Self {
        Self {
            block_ops: Vec::new(),
            new_blocks: Vec::new(),
            updated_headers: Vec::new(),
            deleted_blocks: Vec::new(),
            updated_snapshots: vec![snapshot],
        }
    }

    /// A payload carrying exactly one text edit against a known block.
    pub fn from_text_edit(id: BlockId, edit: TextEdit) -> Self {
        Self {
            block_ops: vec![(id, edit)],
            new_blocks: Vec::new(),
            updated_headers: Vec::new(),
            deleted_blocks: Vec::new(),
            updated_snapshots: Vec::new(),
        }
    }

    /// A payload carrying exactly one block tombstone.
    pub fn from_deletion(id: BlockId) -> Self {
        Self {
            block_ops: Vec::new(),
            new_blocks: Vec::new(),
            updated_headers: Vec::new(),
            deleted_blocks: vec![id],
            updated_snapshots: Vec::new(),
        }
    }
}

// =========================================================================
// Tests
// =========================================================================

#[cfg(test)]
// IntervalSet::from_ranges([lo..hi]) is a genuine single-run selection
// fixture, not an array of ints — clippy's rewrite would be less readable.
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    fn test_store() -> BlockDocument {
        BlockDocument::new(ContextId::new(), PrincipalId::new())
    }

    #[test]
    fn edit_text_overflowing_range_is_out_of_bounds_error() {
        let mut doc = test_store();
        let id = doc
            .insert_block(None, None, Role::User, BlockKind::Text, "héllo ✨", Status::Done, ContentType::Plain)
            .unwrap();
        for (pos, delete) in [(1, usize::MAX), (usize::MAX, 1), (usize::MAX, usize::MAX)] {
            let err = doc.edit_text(&id, pos, "x", delete).expect_err("must refuse");
            assert!(matches!(err, BlockDocumentError::PositionOutOfBounds { .. }), "{err:?}");
        }
        assert_eq!(doc.get_block_snapshot(&id).unwrap().content, "héllo ✨");
        doc.edit_text(&id, 0, "H", 1).unwrap();
        assert_eq!(doc.get_block_snapshot(&id).unwrap().content, "Héllo ✨");
    }

    /// Measure the block-insert hot path at coder scale (append-only, the way a
    /// coding session grows). Run with:
    ///   cargo test -p kaijutsu-kernel bench_append_hot_path -- --ignored --nocapture
    /// This is the budget a hyoushigi `Tick` (an O(1) counter bump) would be added
    /// against — and it exposes the pre-existing O(N log N) `calc_order_key` cost.
    #[test]
    #[ignore = "timing benchmark, run explicitly with --ignored --nocapture"]
    fn bench_append_hot_path() {
        use std::time::Instant;
        for n in [200usize, 1000, 4000] {
            let mut store = test_store();
            let mut last: Option<BlockId> = None;
            let start = Instant::now();
            for _ in 0..n {
                let id = store
                    .insert_block(
                        last.as_ref(),
                        last.as_ref(),
                        Role::Model,
                        BlockKind::Text,
                        "a typical line of streamed model text for a coding turn",
                        Status::Done,
                        ContentType::Plain,
                    )
                    .unwrap();
                last = Some(id);
            }
            let elapsed = start.elapsed();
            println!(
                "N={n:>5}: total={:>8.2}ms  per-insert={:>7.2}µs",
                elapsed.as_secs_f64() * 1000.0,
                elapsed.as_secs_f64() * 1e6 / n as f64,
            );
        }
    }

    #[test]
    fn test_new_store() {
        let store = test_store();
        assert!(store.is_empty());
        assert_eq!(store.block_count(), 0);
        assert_eq!(store.version(), 0);
    }

    #[test]
    fn test_insert_block() {
        let mut store = test_store();

        let id1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id2 = store
            .insert_block(
                Some(&id1),
                Some(&id1),
                Role::Model,
                BlockKind::Text,
                "Hi!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        assert_eq!(store.block_count(), 2);

        let blocks = store.blocks_ordered();
        assert_eq!(blocks[0].id, id1);
        assert_eq!(blocks[0].role, Role::User);
        assert_eq!(blocks[0].content, "Hello!");
        assert_eq!(blocks[1].id, id2);
        assert_eq!(blocks[1].role, Role::Model);
        assert_eq!(blocks[1].parent_id, Some(id1));
    }

    #[test]
    fn test_text_editing() {
        let mut store = test_store();
        let id = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        store.append_text(&id, " World").unwrap();
        let snap = store.get_block_snapshot(&id).unwrap();
        assert_eq!(snap.content, "Hello World");

        store.edit_text(&id, 5, ",", 0).unwrap();
        let snap = store.get_block_snapshot(&id).unwrap();
        assert_eq!(snap.content, "Hello, World");
    }

    #[test]
    fn test_insert_and_order() {
        let mut store = test_store();

        let id1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "First",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id2 = store
            .insert_block(
                None,
                Some(&id1),
                Role::User,
                BlockKind::Text,
                "Second",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id3 = store
            .insert_block(
                None,
                Some(&id2),
                Role::User,
                BlockKind::Text,
                "Third",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let order: Vec<_> = store.blocks_ordered().iter().map(|b| b.id).collect();
        assert_eq!(order, vec![id1, id2, id3]);
    }

    /// Ensure `statuses_ordered()` reads headers without materializing block text.
    #[test]
    fn statuses_ordered_does_not_materialize_block_text() {
        let mut store = test_store();

        let id1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "First",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id2 = store
            .insert_block(
                None,
                Some(&id1),
                Role::Model,
                BlockKind::Text,
                "Second",
                Status::Running,
                ContentType::Plain,
            )
            .unwrap();
        let _id3 = store
            .insert_block(
                None,
                Some(&id2),
                Role::Model,
                BlockKind::Text,
                "Third",
                Status::Error,
                ContentType::Plain,
            )
            .unwrap();

        crate::blocks::content::reset_text_call_count();
        let statuses = store.statuses_ordered();
        assert_eq!(
            crate::blocks::content::text_call_count(),
            0,
            "statuses_ordered() must never call BlockContent::text()"
        );
        assert_eq!(statuses, vec![Status::Done, Status::Running, Status::Error]);

        // Positive control: prove the counter actually observes text()
        // materialization, so the zero above is meaningful and not just an
        // inert counter.
        crate::blocks::content::reset_text_call_count();
        let snaps = store.blocks_ordered();
        assert_eq!(
            crate::blocks::content::text_call_count(),
            snaps.len(),
            "blocks_ordered() calls text() exactly once per live block"
        );
    }

    #[test]
    fn test_insert_after_none_appends_to_end() {
        // Regression: a freshly-created block carries a fresh monotonic tick, so
        // `after = None` must APPEND to the end of the timeline — not prepend to
        // the top. Every production caller that omits `after` (kj block create,
        // search results, doc/beat/drive inserts) wants append. Move-to-front is
        // reserved for the `tick == None` path (move_block), which is
        // unaffected by this contract.
        let mut store = test_store();

        let id1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "First",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id2 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Second",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id3 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Third",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let order: Vec<_> = store.blocks_ordered().iter().map(|b| b.id).collect();
        assert_eq!(order, vec![id1, id2, id3]);
    }

    #[test]
    fn test_set_status() {
        let mut store = test_store();
        let id = store
            .insert_block(
                None,
                None,
                Role::Model,
                BlockKind::ToolCall,
                "{}",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        store.set_status(&id, Status::Running).unwrap();
        assert_eq!(
            store.get_block_snapshot(&id).unwrap().status,
            Status::Running
        );

        store.set_status(&id, Status::Error).unwrap();
        assert_eq!(store.get_block_snapshot(&id).unwrap().status, Status::Error);
    }

    #[test]
    fn test_set_collapsed() {
        let mut store = test_store();
        let id = store
            .insert_block(
                None,
                None,
                Role::Model,
                BlockKind::Thinking,
                "Thinking...",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        store.set_collapsed(&id, true).unwrap();
        assert!(store.get_block_snapshot(&id).unwrap().collapsed);

        store.set_collapsed(&id, false).unwrap();
        assert!(!store.get_block_snapshot(&id).unwrap().collapsed);
    }

    #[test]
    fn test_collapsed_not_restricted_to_thinking() {
        let mut store = test_store();
        let id = store
            .insert_block(
                None,
                None,
                Role::Model,
                BlockKind::ToolCall,
                "{}",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // Should succeed for ToolCall blocks too
        store.set_collapsed(&id, true).unwrap();
        assert!(store.get_block_snapshot(&id).unwrap().collapsed);
    }

    #[test]
    fn test_tool_call_and_result() {
        let mut store = test_store();

        let call_id = store
            .insert_tool_call(
                None,
                None,
                "read_file",
                serde_json::json!({"path": "/etc/hosts"}),
                None,
                None,
            )
            .unwrap();

        let snap = store.get_block_snapshot(&call_id).unwrap();
        assert_eq!(snap.kind, BlockKind::ToolCall);
        assert_eq!(snap.tool_name, Some("read_file".to_string()));
        assert_eq!(snap.status, Status::Running);

        let result_id = store
            .insert_tool_result_block(
                &call_id,
                Some(&call_id),
                "127.0.0.1 localhost",
                false,
                Some(0),
                None,
            )
            .unwrap();

        let snap = store.get_block_snapshot(&result_id).unwrap();
        assert_eq!(snap.kind, BlockKind::ToolResult);
        assert_eq!(snap.parent_id, Some(call_id));
        assert_eq!(snap.tool_call_id, Some(call_id));
        assert!(!snap.is_error);
        assert_eq!(snap.exit_code, Some(0));
    }

    #[test]
    fn test_set_stderr_is_separate_from_content() {
        let mut store = test_store();
        let call_id = store
            .insert_tool_call(None, None, "sh", serde_json::json!({"cmd": "x"}), None, None)
            .unwrap();
        let result_id = store
            .insert_tool_result_block(&call_id, Some(&call_id), "out\n", false, Some(0), None)
            .unwrap();

        // Default: no stderr until set.
        assert_eq!(store.get_block_snapshot(&result_id).unwrap().stderr, None);

        store
            .set_stderr(&result_id, Some("warning: deprecated\n".to_string()))
            .unwrap();

        let snap = store.get_block_snapshot(&result_id).unwrap();
        assert_eq!(snap.content, "out\n", "stdout stays in content");
        assert_eq!(
            snap.stderr.as_deref(),
            Some("warning: deprecated\n"),
            "stderr persisted separately"
        );
    }

    #[test]
    fn test_drift_block() {
        let mut store = test_store();
        let source_ctx = ContextId::new();

        let id = store
            .insert_drift_block(
                None,
                None,
                "Found a race condition",
                source_ctx,
                Some("claude-opus-4-6".to_string()),
                DriftKind::Push,
            )
            .unwrap();

        let snap = store.get_block_snapshot(&id).unwrap();
        assert_eq!(snap.kind, BlockKind::Drift);
        assert_eq!(snap.source_context, Some(source_ctx));
        assert_eq!(snap.drift_kind, Some(DriftKind::Push));
    }

    #[test]
    fn test_file_block() {
        let mut store = test_store();

        let id = store
            .insert_file_block(None, None, "/etc/hosts", "127.0.0.1 localhost")
            .unwrap();

        let snap = store.get_block_snapshot(&id).unwrap();
        assert_eq!(snap.kind, BlockKind::File);
        assert_eq!(snap.role, Role::Asset);
        assert_eq!(snap.file_path, Some("/etc/hosts".to_string()));
        assert_eq!(snap.content, "127.0.0.1 localhost");
    }

    #[test]
    fn test_delete_block() {
        let mut store = test_store();

        let id1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "First",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id2 = store
            .insert_block(
                None,
                Some(&id1),
                Role::User,
                BlockKind::Text,
                "Second",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _id3 = store
            .insert_block(
                None,
                Some(&id2),
                Role::User,
                BlockKind::Text,
                "Third",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        assert_eq!(store.block_count(), 3);

        store.delete_block(&id2).unwrap();

        assert_eq!(store.block_count(), 2);
        assert!(store.get_block_snapshot(&id2).is_none());
        assert!(!store.full_text().contains("Second"));
    }

    #[test]
    fn test_move_block() {
        let mut store = test_store();

        let a = store
            .insert_block(None, None, Role::User, BlockKind::Text, "A", Status::Done, ContentType::Plain)
            .unwrap();
        let b = store
            .insert_block(
                None,
                Some(&a),
                Role::User,
                BlockKind::Text,
                "B",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let c = store
            .insert_block(
                None,
                Some(&b),
                Role::User,
                BlockKind::Text,
                "C",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let ordered = store.blocks_ordered();
        assert_eq!(ordered[0].id, a);
        assert_eq!(ordered[1].id, b);
        assert_eq!(ordered[2].id, c);

        store.move_block(&c, None).unwrap();
        let ordered = store.blocks_ordered();
        assert_eq!(ordered[0].id, c);
        assert_eq!(ordered[1].id, a);
        assert_eq!(ordered[2].id, b);
    }

    #[test]
    fn test_dag_operations() {
        let mut store = test_store();

        let parent = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Question",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let child1 = store
            .insert_block(
                Some(&parent),
                Some(&parent),
                Role::Model,
                BlockKind::Thinking,
                "Thinking...",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let child2 = store
            .insert_block(
                Some(&parent),
                Some(&child1),
                Role::Model,
                BlockKind::Text,
                "Answer",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let children = store.get_children(&parent);
        assert_eq!(children.len(), 2);
        assert!(children.contains(&child1));
        assert!(children.contains(&child2));

        let ancestors = store.get_ancestors(&child1);
        assert_eq!(ancestors, vec![parent]);

        let roots = store.get_roots();
        assert_eq!(roots, vec![parent]);

        assert_eq!(store.get_depth(&parent), 0);
        assert_eq!(store.get_depth(&child1), 1);
    }

    #[test]
    fn test_fork() {
        let mut original = test_store();
        let original_agent = original.principal_id();

        let user_msg = original
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello Claude!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _model_response = original
            .insert_block(
                Some(&user_msg),
                Some(&user_msg),
                Role::Model,
                BlockKind::Text,
                "Hi Ann!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let fork_ctx = ContextId::new();
        let fork_agent = PrincipalId::new();
        let forked = original.fork(fork_ctx, fork_agent);

        assert_eq!(forked.block_count(), 2);
        assert_eq!(forked.context_id(), fork_ctx);

        let blocks = forked.blocks_ordered();
        assert_eq!(blocks[0].content, "Hello Claude!");
        assert_eq!(blocks[1].content, "Hi Ann!");
        assert_eq!(blocks[0].id.context_id, fork_ctx);
        assert_eq!(blocks[1].id.context_id, fork_ctx);
        // Authorship preserved
        assert_eq!(blocks[0].id.principal_id, original_agent);
    }

    #[test]
    fn fork_remaps_edge_to_forked_copy() {
        let mut original = test_store();

        let user_msg = original
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello Claude!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let model_response = original
            .insert_block(
                Some(&user_msg),
                Some(&user_msg),
                Role::Model,
                BlockKind::Text,
                "Hi Ann!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        original
            .set_edge(
                &model_response,
                Some(InputEdge { block: user_msg, shown: Some(5) }),
            )
            .unwrap();

        let fork_ctx = ContextId::new();
        let forked = original.fork(fork_ctx, PrincipalId::new());
        let remapped = |id: BlockId| BlockId::new(fork_ctx, id.principal_id, id.seq);

        let snap = forked.get_block_snapshot(&remapped(model_response)).unwrap();
        assert_eq!(
            snap.edge_block,
            Some(remapped(user_msg)),
            "a copied edge target must remap into the forked context"
        );
        assert_eq!(snap.edge_shown, Some(5), "edge_shown stays meaningful under the remap");
    }

    #[test]
    fn fork_clears_an_edge_naming_a_block_never_in_the_parent() {
        let mut original = test_store();

        let user_msg = original
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello Claude!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        // The kernel does not validate `edge_block` (see `set_edge`); point it at
        // a block id that was never inserted anywhere in the parent.
        let phantom = BlockId::new(original.context_id(), PrincipalId::new(), 99);
        original
            .set_edge(&user_msg, Some(InputEdge { block: phantom, shown: Some(2) }))
            .unwrap();

        let fork_ctx = ContextId::new();
        let forked = original.fork(fork_ctx, PrincipalId::new());
        let remapped = BlockId::new(fork_ctx, user_msg.principal_id, user_msg.seq);

        let snap = forked.get_block_snapshot(&remapped).unwrap();
        assert_eq!(
            snap.edge_block, None,
            "an edge naming nothing in the parent must not survive a fork"
        );
        assert_eq!(snap.edge_shown, None, "edge_shown is meaningless once the edge is cleared");
    }

    #[test]
    fn test_insert_from_snapshot() {
        let mut store = test_store();
        let source_ctx = ContextId::new();

        let drift_id = BlockId::new(store.context_id(), store.principal_id(), 0);
        let drift_snap = BlockSnapshot::drift(
            drift_id,
            None,
            "CAS race condition",
            source_ctx,
            Some("claude-opus-4-6".to_string()),
            DriftKind::Push,
        );

        let id = store.insert_from_snapshot(drift_snap, None).unwrap();
        let snap = store.get_block_snapshot(&id).unwrap();
        assert_eq!(snap.kind, BlockKind::Drift);
        assert_eq!(snap.source_context, Some(source_ctx));
    }

    /// Order/tick decoupling (design §2.2): an appended snapshot's order_key is
    /// the *successor* of the predecessor's key, so within-store order follows
    /// INSERTION order at the sole sequencer — NOT the tick coordinate. A cell
    /// appended after another with an earlier tick still sorts last. The tick
    /// stays the semantic coordinate (stamped on the block), a separate axis from
    /// ordering. (This replaces the pre-decoupling tick-drives-order assertion.)
    #[test]
    fn appended_snapshot_orders_by_insertion_not_tick() {
        let mut store = test_store();
        let (ctx, prin) = (store.context_id(), store.principal_id());
        let ticked = |seq: u64, tick: i64| {
            BlockSnapshotBuilder::new(BlockId::new(ctx, prin, seq), BlockKind::Text)
                .tick(Tick::new(tick))
                .content(format!("beat-{tick}"))
                .build()
        };

        // Insert tick=5 first (first block), then APPEND tick=3 after it.
        let id5 = store.insert_from_snapshot(ticked(0, 5), None).unwrap();
        let _id3 = store.insert_from_snapshot(ticked(1, 3), Some(&id5)).unwrap();

        let order: Vec<i64> = store
            .blocks_ordered()
            .iter()
            .map(|b| b.tick.unwrap().get())
            .collect();
        // Successor keys → the later-inserted append sorts last, regardless of its
        // (earlier) tick. Ticks themselves are preserved verbatim.
        assert_eq!(
            order,
            vec![5, 3],
            "append order follows insertion at the sequencer, not the tick coordinate"
        );
    }

    /// Two blocks on the *same* beat share a tick — a coordinate, not a row id.
    /// With successor keys (design §2.2) the append's key is strictly greater
    /// than its predecessor's, so within-beat order = INSERTION order. Ties at the
    /// tick coordinate remain allowed; ordering no longer depends on a key-equal
    /// BlockId tiebreak.
    #[test]
    fn blocks_on_same_tick_order_by_insertion() {
        let mut store = test_store();
        let (ctx, prin) = (store.context_id(), store.principal_id());
        let ticked = |seq: u64| {
            BlockSnapshotBuilder::new(BlockId::new(ctx, prin, seq), BlockKind::Text)
                .tick(Tick::new(7))
                .content(format!("note-{seq}"))
                .build()
        };

        // Two cells coalesced onto beat 7, appended in seq order 2 then 1.
        let first = store.insert_from_snapshot(ticked(2), None).unwrap();
        let _second = store.insert_from_snapshot(ticked(1), Some(&first)).unwrap();

        let ordered = store.blocks_ordered();
        assert_eq!(ordered.len(), 2);
        // Same tick on both — ties at the coordinate are expected and fine.
        assert!(ordered.iter().all(|b| b.tick == Some(Tick::new(7))));
        // Insertion order wins: seq=2 was inserted first, then seq=1 appended.
        let seqs: Vec<u64> = ordered.iter().map(|b| b.id.seq).collect();
        assert_eq!(seqs, vec![2, 1], "within-beat order follows insertion at the sequencer");
        // And the keys are strictly increasing (successor-derived), not equal.
        let keys: Vec<String> =
            ordered.iter().map(|b| b.order_key.clone().unwrap()).collect();
        assert!(keys[0] < keys[1], "successor keys are strictly increasing within a beat");
    }

    #[test]
    fn test_ordering_stress_100_bisections() {
        let mut store = test_store();

        let first = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "First",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _last = store
            .insert_block(
                None,
                Some(&first),
                Role::User,
                BlockKind::Text,
                "Last",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        for i in 0..100 {
            store
                .insert_block(
                    None,
                    Some(&first),
                    Role::User,
                    BlockKind::Text,
                    format!("Middle-{i}"),
                    Status::Done,
                    ContentType::Plain,
                )
                .unwrap();
        }

        let blocks = store.blocks_ordered();
        assert_eq!(blocks.len(), 102);

        // Verify all blocks present
        assert_eq!(blocks[0].content, "First");
    }

    // ── Sync: deletion propagation ────────────────────────────────────

    // ── Order key: agent suffix ───────────────────────────────────────

    #[test]
    fn test_order_key_has_agent_suffix() {
        let mut store = test_store();
        let suffix = store.agent_order_suffix();

        let id = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let snap = store.get_block_snapshot(&id).unwrap();
        let key = snap.order_key.expect("snapshot should have order_key");
        assert!(
            key.ends_with(&suffix),
            "order_key '{}' should end with agent suffix '{}'",
            key,
            suffix
        );
    }

    /// A key that ends in '0' has no key between it and its prefix, so the
    /// agent suffix that ends every key never contains '0'. Bytes that are
    /// multiples of 62 used to map to '0'.
    #[test]
    fn agent_order_suffix_never_contains_zero() {
        let mut bytes = [7u8; 16];
        bytes[10..14].copy_from_slice(&[0, 62, 124, 186]);
        let store = BlockDocument::new(ContextId::new(), PrincipalId::from_bytes(bytes));
        let suffix = store.agent_order_suffix();
        assert_eq!(suffix.len(), 4);
        assert!(!suffix.contains('0'), "suffix {suffix:?} must not contain '0'");
    }

    #[test]
    fn test_inserts_get_monotonic_ticks() {
        let mut store = test_store();
        let mut ids = Vec::new();
        for i in 0..5 {
            ids.push(
                store
                    .insert_block(
                        ids.last(),
                        ids.last(),
                        Role::Model,
                        BlockKind::Text,
                        format!("line {i}"),
                        Status::Done,
                        ContentType::Plain,
                    )
                    .unwrap(),
            );
        }
        // Ticks are 0..5, gap-free, in insertion order.
        let ticks: Vec<i64> = ids
            .iter()
            .map(|id| store.get_block_snapshot(id).unwrap().tick.unwrap().get())
            .collect();
        assert_eq!(ticks, vec![0, 1, 2, 3, 4]);

        // And blocks_ordered matches tick order.
        let ordered: Vec<String> = store.blocks_ordered().iter().map(|b| b.content.clone()).collect();
        assert_eq!(ordered, vec!["line 0", "line 1", "line 2", "line 3", "line 4"]);
    }

    #[test]
    fn test_tick_order_keys_are_bounded() {
        // The old append path grew order_keys by a char per insert (the O(N^3)
        // cliff). Tick-derived keys stay fixed-width no matter how many blocks.
        let mut store = test_store();
        let mut last = None;
        for _ in 0..500 {
            last = Some(
                store
                    .insert_block(
                        last.as_ref(),
                        last.as_ref(),
                        Role::Model,
                        BlockKind::Text,
                        "x",
                        Status::Done,
                        ContentType::Plain,
                    )
                    .unwrap(),
            );
        }
        let lens: std::collections::HashSet<usize> = store
            .blocks_ordered()
            .iter()
            .map(|b| b.order_key.as_ref().unwrap().len())
            .collect();
        assert_eq!(lens.len(), 1, "all tick-derived order_keys share one bounded length");
    }

    // =====================================================================
    // fork_filtered tests
    // =====================================================================

    /// A store holding one sent message and one unsent draft.
    fn store_with_unsent_draft() -> (BlockDocument, BlockId) {
        let mut store = test_store();
        let sent = store
            .insert_block(
                None, None, Role::User, BlockKind::Text,
                "sent message", Status::Done, ContentType::Plain,
            )
            .unwrap();
        let draft = store
            .insert_block(
                Some(&sent), Some(&sent), Role::User, BlockKind::Text,
                "half-typed prompt", Status::Draft, ContentType::Plain,
            )
            .unwrap();
        (store, draft)
    }

    fn assert_fork_dropped_draft(parent: &BlockDocument, draft: &BlockId, forked: &BlockDocument) {
        assert!(
            forked.blocks_ordered().iter().all(|b| b.status != Status::Draft),
            "a fork must never carry a player's unsent draft"
        );
        assert!(
            forked.blocks_ordered().iter().all(|b| !b.content.contains("half-typed")),
            "the draft text must not appear in the child"
        );
        assert_eq!(forked.block_count(), 1, "the sent message still forks");
        let kept = parent.get_block_snapshot(draft).expect("parent keeps its draft");
        assert_eq!(kept.status, Status::Draft);
        assert_eq!(kept.content, "half-typed prompt");
    }

    #[test]
    fn fork_drops_unsent_draft_and_parent_keeps_it() {
        let (store, draft) = store_with_unsent_draft();
        let forked = store.fork(ContextId::new(), PrincipalId::new());
        assert_fork_dropped_draft(&store, &draft, &forked);
    }

    /// Capture the `warn` lines a closure emits.
    fn capture_logs(f: impl FnOnce()) -> String {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn a_dropped_draft_logs_ids_length_and_hash_but_not_text() {
        let (store, draft) = store_with_unsent_draft();
        let child = ContextId::new();
        let logs = capture_logs(|| {
            store.fork(child, PrincipalId::new());
        });
        assert_eq!(logs.lines().count(), 1, "one line per dropped draft: {logs}");
        assert!(logs.contains("fork left an unsent draft with its parent"), "{logs}");
        for needle in [
            format!("parent_context={}", store.context_id()),
            format!("child_context={child}"),
            format!("principal={}", draft.principal_id),
            format!("block_id={}", draft.to_key()),
            "chars=17".to_string(),
            "content_hash=".to_string(),
        ] {
            assert!(logs.contains(&needle), "missing {needle} in {logs}");
        }
        assert!(!logs.contains("half-typed"), "the text must not be logged: {logs}");
    }

    #[test]
    fn a_draft_the_selection_or_predicate_already_excludes_still_logs_once() {
        let (store, _draft) = store_with_unsent_draft();
        // Position 0 is the sent message; the selection leaves the draft out.
        let by_selection = ForkBlockFilter {
            selection: Some(IntervalSet::from_ranges([0..1])),
            ..Default::default()
        };
        // The predicate drops every user block, the draft included.
        let by_predicate = ForkBlockFilter {
            exclude_roles: ["User".to_string()].into_iter().collect(),
            ..Default::default()
        };
        for filter in [by_selection, by_predicate] {
            let logs = capture_logs(|| {
                store.fork_filtered(ContextId::new(), PrincipalId::new(), u64::MAX, &filter);
            });
            assert_eq!(logs.lines().count(), 1, "{logs}");
        }
    }

    #[test]
    fn dropping_a_draft_does_not_shift_selection_positions() {
        let mut store = test_store();
        let mut last = None;
        for (text, status) in [
            ("a", Status::Done), ("b", Status::Done), ("half-typed", Status::Draft), ("c", Status::Done),
        ] {
            let id = store
                .insert_block(last.as_ref(), last.as_ref(), Role::User, BlockKind::Text, text, status, ContentType::Plain)
                .unwrap();
            last = Some(id);
        }
        // Position 3 is "c" in the parent's log, draft included.
        let filter = ForkBlockFilter {
            selection: Some(IntervalSet::from_ranges([3..4])),
            ..Default::default()
        };
        let forked = store.fork_filtered(ContextId::new(), PrincipalId::new(), u64::MAX, &filter);
        let texts: Vec<_> = forked.blocks_ordered().into_iter().map(|b| b.content).collect();
        assert_eq!(texts, vec!["c".to_string()]);
    }

    /// A sent message that names a draft as parent and edge target.
    fn store_with_links_to_a_draft() -> (BlockDocument, BlockId) {
        let (mut store, draft) = store_with_unsent_draft();
        let linked = store
            .insert_block(
                Some(&draft), Some(&draft), Role::Model, BlockKind::Text,
                "linked", Status::Done, ContentType::Plain,
            )
            .unwrap();
        store
            .set_edge(&linked, Some(InputEdge { block: draft, shown: Some(3) }))
            .unwrap();
        (store, linked)
    }

    fn assert_links_cleared(forked: &BlockDocument, linked: &BlockId) {
        let copy = forked
            .get_block_snapshot(&BlockId::new(forked.context_id(), linked.principal_id, linked.seq))
            .expect("the linked block forks");
        assert_eq!(copy.parent_id, None, "parent link to a dropped draft is cleared");
        assert_eq!(copy.edge_block, None, "edge to a dropped draft is cleared");
        assert_eq!(copy.edge_shown, None);
    }

    #[test]
    fn fork_clears_links_to_a_dropped_draft() {
        let (store, linked) = store_with_links_to_a_draft();
        assert_links_cleared(&store.fork(ContextId::new(), PrincipalId::new()), &linked);
    }

    #[test]
    fn fork_filtered_clears_links_to_a_dropped_draft() {
        let (store, linked) = store_with_links_to_a_draft();
        let forked = store.fork_filtered(
            ContextId::new(), PrincipalId::new(), u64::MAX, &ForkBlockFilter::default(),
        );
        assert_links_cleared(&forked, &linked);
    }

    #[test]
    fn fork_filtered_drops_unsent_draft() {
        let (store, draft) = store_with_unsent_draft();
        let forked = store.fork_filtered(
            ContextId::new(), PrincipalId::new(), u64::MAX, &ForkBlockFilter::default(),
        );
        assert_fork_dropped_draft(&store, &draft, &forked);
    }

    #[test]
    fn test_fork_filtered_empty_filter_includes_all() {
        let mut store = test_store();

        let b1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b2 = store
            .insert_block(
                Some(&b1),
                Some(&b1),
                Role::Model,
                BlockKind::Text,
                "world",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let filter = ForkBlockFilter::default();
        let new_ctx = ContextId::new();
        let new_agent = PrincipalId::new();
        let forked = store.fork_filtered(new_ctx, new_agent, u64::MAX, &filter);

        assert_eq!(forked.block_count(), 2);
    }

    #[test]
    fn test_fork_filtered_exclude_kinds() {
        let mut store = test_store();

        let b1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b2 = store
            .insert_block(
                Some(&b1),
                Some(&b1),
                Role::Model,
                BlockKind::Thinking,
                "hmm",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b3 = store
            .insert_block(
                Some(&b1),
                None,
                Role::Model,
                BlockKind::Text,
                "response",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let mut filter = ForkBlockFilter::default();
        filter.exclude_kinds.insert("Thinking".to_string());

        let new_ctx = ContextId::new();
        let new_agent = PrincipalId::new();
        let forked = store.fork_filtered(new_ctx, new_agent, u64::MAX, &filter);

        assert_eq!(forked.block_count(), 2, "Thinking block should be excluded");
    }

    #[test]
    fn test_fork_filtered_exclude_roles() {
        let mut store = test_store();

        let b1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b2 = store
            .insert_block(
                Some(&b1),
                Some(&b1),
                Role::Tool,
                BlockKind::ToolResult,
                "result",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b3 = store
            .insert_block(
                Some(&b1),
                None,
                Role::Model,
                BlockKind::Text,
                "response",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let mut filter = ForkBlockFilter::default();
        filter.exclude_roles.insert("Tool".to_string());

        let new_ctx = ContextId::new();
        let new_agent = PrincipalId::new();
        let forked = store.fork_filtered(new_ctx, new_agent, u64::MAX, &filter);

        assert_eq!(
            forked.block_count(),
            2,
            "Tool role blocks should be excluded"
        );
    }

    #[test]
    fn test_fork_filtered_selection_keeps_tail() {
        let mut store = test_store();

        let b1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "msg 1",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let b2 = store
            .insert_block(
                Some(&b1),
                Some(&b1),
                Role::Model,
                BlockKind::Text,
                "msg 2",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let b3 = store
            .insert_block(
                Some(&b2),
                Some(&b2),
                Role::User,
                BlockKind::Text,
                "msg 3",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b4 = store
            .insert_block(
                Some(&b3),
                Some(&b3),
                Role::Model,
                BlockKind::Text,
                "msg 4",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // The retired `max_blocks: Some(2)` is now `--include end-2:` — over a
        // 4-block log that's positions 2..4 (the last two).
        let filter = ForkBlockFilter {
            selection: Some(IntervalSet::from_ranges([2..4])),
            ..Default::default()
        };

        let new_ctx = ContextId::new();
        let new_agent = PrincipalId::new();
        let forked = store.fork_filtered(new_ctx, new_agent, u64::MAX, &filter);

        assert_eq!(forked.block_count(), 2, "Should only keep last 2 blocks");
    }

    /// A log authored by two principals, interleaved in TIME: document order
    /// (by tick/order_key) is t0,t1,t2,t3, but `BTreeMap<BlockId>` order is
    /// principal-major — all of `p_lo`'s blocks (ticks 1,3) then all of
    /// `p_hi`'s (ticks 0,2) → [1,3,0,2]. Any position-dependent fork op that
    /// walks `blocks.values()` instead of order_key order will pick wrong.
    fn interleaved_principal_log() -> BlockDocument {
        let ctx = ContextId::new();
        let (a, b) = (PrincipalId::new(), PrincipalId::new());
        let (p_lo, p_hi) = if a < b { (a, b) } else { (b, a) };
        let mut store = BlockDocument::new(ctx, p_lo);
        let new_blocks = vec![
            snap_for(ctx, p_hi, 0, 0),
            snap_for(ctx, p_lo, 0, 1),
            snap_for(ctx, p_hi, 1, 2),
            snap_for(ctx, p_lo, 1, 3),
        ];
        for snapshot in new_blocks {
            store.insert_from_snapshot(snapshot, None).unwrap();
        }
        store
    }

    /// Ticks of a store's blocks in document order.
    fn doc_ticks(store: &BlockDocument) -> Vec<i64> {
        store
            .block_ids_ordered()
            .iter()
            .map(|id| store.get_block_snapshot(id).unwrap().tick.unwrap().get())
            .collect()
    }

    #[test]
    fn fork_filtered_selection_indexes_document_order_not_blockid() {
        let store = interleaved_principal_log();
        // Fixture sanity: document order is by tick, BTreeMap order is not.
        assert_eq!(doc_ticks(&store), vec![0, 1, 2, 3], "fixture: document order is by tick");

        // `end-2:` over the 4-block document = positions 2..4 = ticks {2,3}.
        let filter = ForkBlockFilter {
            selection: Some(IntervalSet::from_ranges([2..4])),
            ..Default::default()
        };
        let forked = store.fork_filtered(ContextId::new(), PrincipalId::new(), u64::MAX, &filter);
        assert_eq!(
            doc_ticks(&forked),
            vec![2, 3],
            "selection must index document (order_key) order, not principal-major BlockId order"
        );
    }

    #[test]
    fn test_fork_filtered_exclude_block_ids() {
        let mut store = test_store();

        let b1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "keep me",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let b2 = store
            .insert_block(
                Some(&b1),
                Some(&b1),
                Role::Model,
                BlockKind::Text,
                "exclude me",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b3 = store
            .insert_block(
                Some(&b2),
                Some(&b2),
                Role::User,
                BlockKind::Text,
                "also keep",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let mut filter = ForkBlockFilter::default();
        filter.exclude_block_ids.insert(b2.to_key());

        let new_ctx = ContextId::new();
        let new_agent = PrincipalId::new();
        let forked = store.fork_filtered(new_ctx, new_agent, u64::MAX, &filter);

        assert_eq!(forked.block_count(), 2, "Specific block should be excluded");
    }

    #[test]
    fn fork_filtered_clears_omitted_links_and_remaps_surviving_links() {
        let mut store = test_store();
        let root = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "root",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let dropped_parent = store
            .insert_block(
                Some(&root),
                Some(&root),
                Role::Model,
                BlockKind::Text,
                "dropped parent",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let retained_child = store
            .insert_block(
                Some(&dropped_parent),
                Some(&dropped_parent),
                Role::User,
                BlockKind::Text,
                "retained child",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let retained_child_of_root = store
            .insert_block(
                Some(&root),
                Some(&retained_child),
                Role::Model,
                BlockKind::Text,
                "retained child of root",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let dropped_call = store
            .insert_tool_call(
                Some(&root),
                Some(&retained_child_of_root),
                "dropped_tool",
                serde_json::json!({"input": "dropped"}),
                None,
                None,
            )
            .unwrap();
        let retained_result_of_dropped_call = store
            .insert_tool_result_block(
                &dropped_call,
                Some(&dropped_call),
                "retained result",
                false,
                Some(0),
                None,
            )
            .unwrap();
        let retained_call = store
            .insert_tool_call(
                Some(&root),
                Some(&retained_result_of_dropped_call),
                "retained_tool",
                serde_json::json!({"input": "retained"}),
                None,
                None,
            )
            .unwrap();
        let retained_result = store
            .insert_tool_result_block(
                &retained_call,
                Some(&retained_call),
                "retained result",
                false,
                Some(0),
                None,
            )
            .unwrap();

        let mut filter = ForkBlockFilter::default();
        filter.exclude_block_ids.insert(dropped_parent.to_key());
        filter.exclude_block_ids.insert(dropped_call.to_key());

        let new_ctx = ContextId::new();
        let forked = store.fork_filtered(new_ctx, PrincipalId::new(), u64::MAX, &filter);
        let remapped = |id: BlockId| BlockId::new(new_ctx, id.principal_id, id.seq);

        assert_eq!(
            forked.get_block_snapshot(&remapped(retained_child)).unwrap().parent_id,
            None,
            "a retained block must not point at an omitted parent"
        );
        assert_eq!(
            forked
                .get_block_snapshot(&remapped(retained_child_of_root))
                .unwrap()
                .parent_id,
            Some(remapped(root)),
            "a retained parent must remap into the child document"
        );

        let dropped_result = forked
            .get_block_snapshot(&remapped(retained_result_of_dropped_call))
            .unwrap();
        assert_eq!(
            dropped_result.parent_id, None,
            "a retained result must not point at an omitted call"
        );
        assert_eq!(
            dropped_result.tool_call_id, None,
            "a retained result must not retain an omitted tool-call id"
        );

        let live_result = forked.get_block_snapshot(&remapped(retained_result)).unwrap();
        assert_eq!(live_result.parent_id, Some(remapped(retained_call)));
        assert_eq!(live_result.tool_call_id, Some(remapped(retained_call)));
    }

    #[test]
    fn fork_filtered_remaps_surviving_edge_and_clears_omitted_edge() {
        let mut store = test_store();
        let root = store
            .insert_block(None, None, Role::User, BlockKind::Text, "root", Status::Done, ContentType::Plain)
            .unwrap();
        let dropped = store
            .insert_block(
                Some(&root),
                Some(&root),
                Role::Model,
                BlockKind::Text,
                "dropped",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let retained = store
            .insert_block(
                Some(&root),
                Some(&root),
                Role::User,
                BlockKind::Text,
                "retained",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let with_surviving_edge = store
            .insert_block(
                Some(&retained),
                Some(&retained),
                Role::Model,
                BlockKind::Text,
                "surviving edge",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let with_omitted_edge = store
            .insert_block(
                Some(&retained),
                Some(&with_surviving_edge),
                Role::Model,
                BlockKind::Text,
                "omitted edge",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        store
            .set_edge(
                &with_surviving_edge,
                Some(InputEdge { block: retained, shown: Some(4) }),
            )
            .unwrap();
        store
            .set_edge(
                &with_omitted_edge,
                Some(InputEdge { block: dropped, shown: Some(9) }),
            )
            .unwrap();

        let mut filter = ForkBlockFilter::default();
        filter.exclude_block_ids.insert(dropped.to_key());

        let new_ctx = ContextId::new();
        let forked = store.fork_filtered(new_ctx, PrincipalId::new(), u64::MAX, &filter);
        let remapped = |id: BlockId| BlockId::new(new_ctx, id.principal_id, id.seq);

        let surviving = forked.get_block_snapshot(&remapped(with_surviving_edge)).unwrap();
        assert_eq!(
            surviving.edge_block,
            Some(remapped(retained)),
            "a surviving edge target remaps into the child"
        );
        assert_eq!(surviving.edge_shown, Some(4), "edge_shown stays meaningful under the remap");

        let omitted = forked.get_block_snapshot(&remapped(with_omitted_edge)).unwrap();
        assert_eq!(
            omitted.edge_block, None,
            "an edge naming an omitted block must not survive fork_filtered"
        );
        assert_eq!(
            omitted.edge_shown, None,
            "edge_shown is cleared alongside the omitted edge"
        );
    }

    #[test]
    fn test_fork_filtered_combined_criteria() {
        let mut store = test_store();

        let b1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "question",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b2 = store
            .insert_block(
                Some(&b1),
                Some(&b1),
                Role::Model,
                BlockKind::Thinking,
                "thinking...",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b3 = store
            .insert_block(
                Some(&b1),
                None,
                Role::Tool,
                BlockKind::ToolResult,
                "tool output",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _b4 = store
            .insert_block(
                Some(&b1),
                None,
                Role::Model,
                BlockKind::Text,
                "answer",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let mut filter = ForkBlockFilter::default();
        filter.exclude_kinds.insert("Thinking".to_string());
        filter.exclude_roles.insert("Tool".to_string());

        let new_ctx = ContextId::new();
        let new_agent = PrincipalId::new();
        let forked = store.fork_filtered(new_ctx, new_agent, u64::MAX, &filter);

        // Should keep: user text + model text = 2
        assert_eq!(
            forked.block_count(),
            2,
            "Thinking + Tool blocks should be excluded"
        );
    }

    // =====================================================================
    // fork_filtered timestamp semantics
    // =====================================================================

    #[test]
    fn test_fork_filtered_uses_wall_clock_timestamp() {
        // Same as above but through fork_filtered to verify both paths.
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let mut store = BlockDocument::new(ctx, agent);

        let ts_early = 1_000_000u64;
        let ts_late = 3_000_000u64;

        let id1 = store.new_block_id();
        let h1 = BlockHeader {
            id: id1,
            parent_id: None,
            role: Role::User,
            kind: BlockKind::Text,
            status: Status::Done,
            collapsed: false,
            ephemeral: false,
            excluded: false,
            created_at: ts_early,
            updated_at: 0,
            tool_kind: None,
            exit_code: None,
            is_error: false,
            content_type: ContentType::Plain,
            task_status: TaskStatus::default(),
        };
        store.blocks.insert(
            id1,
            BlockContent::with_content(h1, "keep", agent, "V".to_string(), None),
        );
        store.version += 1;

        let id2 = store.new_block_id();
        let h2 = BlockHeader {
            id: id2,
            parent_id: Some(id1),
            role: Role::Model,
            kind: BlockKind::Text,
            status: Status::Done,
            collapsed: false,
            ephemeral: false,
            excluded: false,
            created_at: ts_late,
            updated_at: 0,
            tool_kind: None,
            exit_code: None,
            is_error: false,
            content_type: ContentType::Plain,
            task_status: TaskStatus::default(),
        };
        store.blocks.insert(
            id2,
            BlockContent::with_content(h2, "drop", agent, "W".to_string(), None),
        );
        store.version += 1;

        // Fork at cutoff between the two timestamps, with empty filter
        let cutoff = 2_000_000u64;
        let filter = ForkBlockFilter::default();
        let new_ctx = ContextId::new();
        let new_agent = PrincipalId::new();
        let forked = store.fork_filtered(new_ctx, new_agent, cutoff, &filter);

        assert_eq!(
            forked.block_count(),
            1,
            "Only the early block should survive the timestamp cutoff"
        );
        let snaps = forked.blocks_ordered();
        assert_eq!(snaps[0].content, "keep");
    }

    /// `set_task_status` updates the field, independent of `status` — a
    /// separate register, not a repaint of it.
    #[test]
    fn test_set_task_status_updates_field_independent_of_status() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let mut store = BlockDocument::new(ctx, agent);
        let block_id = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Task,
                "Buy milk",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let snap_before = store.get_block_snapshot(&block_id).unwrap();
        assert_eq!(snap_before.task_status, TaskStatus::Open);
        assert_eq!(snap_before.status, Status::Done);

        store
            .set_task_status(&block_id, TaskStatus::InProgress)
            .unwrap();

        let snap_after = store.get_block_snapshot(&block_id).unwrap();
        assert_eq!(snap_after.task_status, TaskStatus::InProgress);
        // status (the tool-execution-shaped field) is untouched by a task
        // status change — confirms task_status is a genuinely separate
        // register, not a repaint of `status`.
        assert_eq!(snap_after.status, Status::Done);
    }

    // ── Order/tick decoupling + seq lanes (design §2, §3) ─────────────────

    /// Build a canonical-keyed, ticked snapshot under an explicit principal.
    fn snap_for(
        ctx: ContextId,
        principal: PrincipalId,
        seq: u64,
        tick: i64,
    ) -> BlockSnapshot {
        let key = format!("V{}AAAA", base62_encode_padded(tick, 11));
        BlockSnapshotBuilder::new(BlockId::new(ctx, principal, seq), BlockKind::Text)
            .tick(Tick::new(tick))
            .order_key(key)
            .content(format!("beat-{tick}"))
            .build()
    }

    #[test]
    fn insert_from_snapshot_bumps_next_tick() {
        let ctx = ContextId::new();
        let prin = PrincipalId::new();
        let foreign = PrincipalId::new();
        let mut store = BlockDocument::new(ctx, prin);

        // A beat block lands at tick 50 via the single-snapshot insert path (the
        // materialize-barrier shape). On a fresh store next_tick starts at 0.
        let beat_at_50 = snap_for(ctx, foreign, 0, 50);
        let beat_id = store.insert_from_snapshot(beat_at_50, None).unwrap();

        // next_tick must now be past 50, so an ordinary append stamps tick > 50.
        let fresh = store
            .insert_block(
                Some(&beat_id),
                Some(&beat_id),
                Role::Model,
                BlockKind::Text,
                "ordinary append",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let snap = store.get_block_snapshot(&fresh).unwrap();
        let appended_tick = snap.tick.expect("the appended block carries a tick");
        assert!(
            appended_tick.get() > 50,
            "an ordinary append after a tick-50 snapshot insert must stamp tick > 50, got {}",
            appended_tick.get(),
        );

        // ...and it sorts LAST: a stale next_tick would mint a mid-document key.
        let ordered = store.block_ids_ordered();
        assert_eq!(
            *ordered.last().unwrap(),
            fresh,
            "the ordinary append must sort after the snapshot-inserted beat block"
        );
    }

    #[test]
    fn fork_seeds_tick_and_seq_lanes() {
        #[derive(Clone, Copy)]
        enum Variant {
            Fork,
            Filtered,
        }

        for variant in [Variant::Fork, Variant::Filtered] {
            let ctx = ContextId::new();
            let prin = PrincipalId::new();
            let other = PrincipalId::new(); // P != fork principal
            let mut store = BlockDocument::new(ctx, prin);

            // Blocks authored by P (other), ticks 0..5.
            for t in 0..5 {
                store
                    .insert_from_snapshot(snap_for(ctx, other, t as u64, t), None)
                    .unwrap();
            }
            let max_p_seq = 4u64;

            let new_ctx = ContextId::new();
            let fork_prin = PrincipalId::new();
            let forked = match variant {
                Variant::Fork => store.fork(new_ctx, fork_prin),
                Variant::Filtered => {
                    store.fork_filtered(new_ctx, fork_prin, u64::MAX, &ForkBlockFilter::default())
                }
            };
            let mut forked = forked;

            // next_seq_for(P) == max P seq + 1.
            assert_eq!(
                forked.next_seq_for(other),
                max_p_seq + 1,
                "fork must seed the foreign principal's seq lane"
            );

            // Fresh insert stamps tick N+1 (max copied tick was 4) and sorts last.
            let fresh = forked
                .insert_block(
                    None,
                    None,
                    Role::Model,
                    BlockKind::Text,
                    "fresh",
                    Status::Done,
                    ContentType::Plain,
                )
                .unwrap();
            let snap = forked.get_block_snapshot(&fresh).unwrap();
            assert_eq!(snap.tick, Some(Tick::new(5)), "fork must seed next_tick past max copied tick");
            assert_eq!(
                *forked.block_ids_ordered().last().unwrap(),
                fresh,
                "fresh insert into a fork must sort last"
            );
        }
    }

    #[test]
    fn seq_lanes_cover_foreign_principals_after_restore() {
        let ctx = ContextId::new();
        let prin = PrincipalId::new();
        let foreign = PrincipalId::new();

        // Build a source store with foreign-authored blocks (one deleted).
        let mut src = BlockDocument::new(ctx, prin);
        for t in 0..3 {
            src.insert_from_snapshot(snap_for(ctx, foreign, t as u64, t), None)
                .unwrap();
        }
        let deleted_id = BlockId::new(ctx, foreign, 3);
        src.insert_from_snapshot(snap_for(ctx, foreign, 3, 3), None)
            .unwrap();
        src.delete_block(&deleted_id).unwrap();

        // (a) from_block_rows restores the foreign lane (tombstone included → max+1).
        let tombstones = src.tombstone_snapshots().into_iter().map(|b| b.id).collect();
        let restored = BlockDocument::from_block_rows(
            ctx, prin, src.blocks_ordered(), tombstones, &src.seq_lanes(), src.version(),
        )
        .unwrap();
        assert_eq!(
            restored.next_seq_for(foreign),
            4,
            "from_block_rows must seed the foreign lane past the tombstoned max seq"
        );

        // A subsequent insert of the reserved id does not DuplicateBlock.
        let mut restored = restored;
        let reserved = restored.reserve_block_id(foreign);
        assert_eq!(reserved.seq, 4, "reserved seq is max+1 in the foreign lane");
        let snap = snap_for(ctx, foreign, reserved.seq, 100);
        assert!(
            restored.insert_from_snapshot(snap, None).is_ok(),
            "inserting the reserved id must not DuplicateBlock"
        );

        // Own-principal minting via insert_block stays in the store's own lane.
        let own_before = restored.next_seq_for(prin);
        restored
            .insert_block(None, None, Role::Model, BlockKind::Text, "own", Status::Done, ContentType::Plain)
            .unwrap();
        assert_eq!(
            restored.next_seq_for(prin),
            own_before + 1,
            "own-principal minting advances only the own lane"
        );

        // (b) fork seeds the foreign lane from the LIVE blocks it copies.
        // Forks do not carry tombstones, so the deleted seq=3 does not travel —
        // the fork's lane is max-live-seq + 1 = 3, and seq 3 is free to re-mint
        // in the fork. (from_block_rows above DOES carry the tombstone → lane 4.)
        let forked = src.fork(ContextId::new(), prin);
        assert_eq!(
            forked.next_seq_for(foreign),
            3,
            "fork seeds the foreign lane from copied live blocks (tombstones do not travel)"
        );
    }

    #[test]
    fn reserve_block_id_claims_and_advances() {
        let ctx = ContextId::new();
        let prin = PrincipalId::new();
        let mut store = BlockDocument::new(ctx, prin);
        let player = PrincipalId::new();

        let first = store.reserve_block_id(player);
        assert_eq!(first.seq, 0, "first reserved seq in a virgin lane is 0");
        assert_eq!(first.principal_id, player);

        // Simulate a failed insert: we never insert `first`. The lane still
        // advances — a seq gap is benign (monotonic-unique, not dense).
        let second = store.reserve_block_id(player);
        assert_eq!(second.seq, 1, "subsequent reserve mints +1 even if the prior insert failed");

        // next_seq_for reflects the claimed lane.
        assert_eq!(store.next_seq_for(player), 2);
    }
}
