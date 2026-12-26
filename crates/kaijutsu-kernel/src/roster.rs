//! Live roster materialized view backed by `kernel.db`.
//!
//! Liveness (`RosterRow::live`) is re-derived on every [`RosterStore::reconcile`]
//! pass rather than trusted across restarts. Recency/staleness checks use the
//! kernel's `recorded_at` timestamp; `observed_at` is display/provenance only.
//! Availability is client-reported routing data, not authorization.
//! These tables hold current state only; transitions are emitted via telemetry.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use kaijutsu_types::{ContextId, PrincipalId};

use crate::kernel_db::{KernelDb, KernelDbResult};

/// Roster subject: a principal (human) or a context (agent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RosterEntity {
    Principal(PrincipalId),
    Context(ContextId),
}

impl RosterEntity {
    pub fn kind_str(&self) -> &'static str {
        match self {
            RosterEntity::Principal(_) => "principal",
            RosterEntity::Context(_) => "context",
        }
    }

    pub fn id_bytes(&self) -> [u8; 16] {
        match self {
            RosterEntity::Principal(p) => *p.as_bytes(),
            RosterEntity::Context(c) => *c.as_bytes(),
        }
    }

    pub fn from_parts(kind: &str, id: &[u8]) -> Option<Self> {
        match kind {
            "principal" => PrincipalId::try_from_slice(id).map(RosterEntity::Principal),
            "context" => ContextId::try_from_slice(id).map(RosterEntity::Context),
            _ => None,
        }
    }

    /// Full hex id for structured outputs (`kj roster list`, `/run/roster`).
    pub fn to_hex(&self) -> String {
        match self {
            RosterEntity::Principal(p) => p.to_hex(),
            RosterEntity::Context(c) => c.to_hex(),
        }
    }

    /// Short id for table display only.
    pub fn short(&self) -> String {
        match self {
            RosterEntity::Principal(p) => p.short(),
            RosterEntity::Context(c) => c.short(),
        }
    }
}

/// How liveness is known for a presence row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LivenessKind {
    /// Open connection (`PeerRegistry`); death observed on detach.
    Bound,
    /// Block-log activity within a recency window over `recorded_at`.
    Recent,
    /// External authoritative fact re-verified each refresh (reserved).
    Attested,
}

impl LivenessKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LivenessKind::Bound => "bound",
            LivenessKind::Recent => "recent",
            LivenessKind::Attested => "attested",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bound" => Some(LivenessKind::Bound),
            "recent" => Some(LivenessKind::Recent),
            "attested" => Some(LivenessKind::Attested),
            _ => None,
        }
    }
}

/// Client-reported attention state (routing data only; clients map platform
/// states like locked/screensaver to `Away` before reporting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Availability {
    Active,
    Idle,
    Away,
    Dnd,
}

impl Availability {
    pub fn as_str(&self) -> &'static str {
        match self {
            Availability::Active => "active",
            Availability::Idle => "idle",
            Availability::Away => "away",
            Availability::Dnd => "dnd",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Availability::Active),
            "idle" => Some(Availability::Idle),
            "away" => Some(Availability::Away),
            "dnd" => Some(Availability::Dnd),
            _ => None,
        }
    }
}

/// One producer's current presence claim for [`RosterStore::reconcile`].
/// Rows omitted from the next reconcile for the same `source` are pruned.
#[derive(Debug, Clone)]
pub struct PresenceSnapshotRow {
    /// Producer-local unique key within `source`.
    pub source_local_id: String,
    pub entity: RosterEntity,
    /// Display label; `None` preserves any existing label.
    pub entity_label: Option<String>,
    pub host: Option<String>,
    pub pid: Option<u32>,
    pub proc_start: Option<i64>,
    /// Source clock timestamp (display/provenance only).
    pub observed_at: Option<i64>,
    /// Liveness verdict computed by the source.
    pub live: bool,
}

/// Joined roster entry returned by [`RosterStore::snapshot`].
#[derive(Debug, Clone)]
pub struct RosterRow {
    pub entity: RosterEntity,
    pub label: Option<String>,
    pub entity_first_seen_at: i64,
    // Presence fields are `None` for status-only entities whose liveness is unknown.
    pub source: Option<String>,
    pub source_local_id: Option<String>,
    pub liveness_kind: Option<LivenessKind>,
    pub host: Option<String>,
    pub pid: Option<u32>,
    pub proc_start: Option<i64>,
    pub presence_first_seen_at: Option<i64>,
    pub live: Option<bool>,
    pub observed_at: Option<i64>,
    pub recorded_at: Option<i64>,
    pub status_text: Option<String>,
    pub availability: Option<Availability>,
    pub status_observed_at: Option<i64>,
    pub status_recorded_at: Option<i64>,
}

/// Kernel-wide roster store (`kernel.db` persistence + in-memory coherence stamps).
pub struct RosterStore {
    db: Arc<parking_lot::Mutex<KernelDb>>,
    generation: AtomicU64,
    /// Unix-millis of this process's last completed refresh, or `0` if not yet refreshed.
    /// Readers check this before trusting rows persisted from a prior process.
    refreshed_at: AtomicI64,
}

impl RosterStore {
    pub fn new(db: Arc<parking_lot::Mutex<KernelDb>>) -> Self {
        Self { db, generation: AtomicU64::new(1), refreshed_at: AtomicI64::new(0) }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Unix-millis of this process's last refresh, or `None` before the first refresh.
    pub fn refreshed_at(&self) -> Option<i64> {
        match self.refreshed_at.load(Ordering::Acquire) {
            0 => None,
            ts => Some(ts),
        }
    }

    /// Record a completed refresh pass at `ts` and bump generation.
    pub fn mark_refreshed(&self, ts: i64) {
        self.refreshed_at.store(ts, Ordering::Release);
        self.bump_generation();
    }

    /// Upsert `rows` for `source` and prune any previously stored rows under `source`
    /// absent from this snapshot. Returns the pruned `source_local_id`s.
    pub fn reconcile(
        &self,
        source: &str,
        liveness_kind: LivenessKind,
        rows: &[PresenceSnapshotRow],
        recorded_at: i64,
    ) -> KernelDbResult<Vec<String>> {
        let removed = self.db.lock().roster_reconcile_presence(source, liveness_kind, rows, recorded_at)?;
        self.bump_generation();
        Ok(removed)
    }

    /// Write one entity's self-reported status. Callers supply connection-stamped
    /// `RosterEntity` values rather than client-supplied names.
    pub fn write_status(
        &self,
        entity: RosterEntity,
        entity_label: Option<&str>,
        status_text: Option<&str>,
        availability: Availability,
        observed_at: Option<i64>,
        recorded_at: i64,
    ) -> KernelDbResult<()> {
        self.db.lock().roster_write_status(
            entity,
            entity_label,
            status_text,
            availability,
            observed_at,
            recorded_at,
        )?;
        self.bump_generation();
        Ok(())
    }

    /// Current roster view ordered by `(source, source_local_id)`.
    /// Callers check [`Self::refreshed_at`] before treating persisted rows as current.
    pub fn snapshot(&self) -> KernelDbResult<Vec<RosterRow>> {
        self.db.lock().roster_snapshot()
    }

    /// Stored availability for `entity`, used to preserve standing `dnd`/`away`
    /// on text-only status updates.
    pub fn current_availability(&self, entity: RosterEntity) -> KernelDbResult<Option<Availability>> {
        self.db.lock().roster_get_availability(entity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_db::{ContextRow, KernelDb, KernelDbError};
    use kaijutsu_types::ContextState;

    fn db_with_context() -> (Arc<parking_lot::Mutex<KernelDb>>, ContextId) {
        let db = KernelDb::temporary().expect("temporary KernelDb");
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let ctx_id = ContextId::new();
        let row = ContextRow {
            context_id: ctx_id,
            label: Some("test-ctx".to_string()),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: PrincipalId::system(),
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            concluded_at: None,
            workspace_id: Some(ws),
            preset_id: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        };
        db.insert_context_with_document(&row, ws).expect("create context");
        (Arc::new(parking_lot::Mutex::new(db)), ctx_id)
    }

    fn bound_row(local_id: &str, entity: RosterEntity, recorded_at: i64) -> PresenceSnapshotRow {
        PresenceSnapshotRow {
            source_local_id: local_id.to_string(),
            entity,
            entity_label: Some("moltar-app".to_string()),
            host: Some("moltar".to_string()),
            pid: None,
            proc_start: None,
            observed_at: Some(recorded_at),
            live: true,
        }
    }

    #[test]
    fn a_reconciled_row_reads_back_live() {
        let (db, ctx) = db_with_context();
        let store = RosterStore::new(db);
        let entity = RosterEntity::Context(ctx);
        store
            .reconcile("peer_registry", LivenessKind::Bound, &[bound_row("win-a", entity, 100)], 100)
            .unwrap();

        let snap = store.snapshot().unwrap();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].entity, entity);
        assert_eq!(snap[0].live, Some(true));
        assert_eq!(snap[0].liveness_kind, Some(LivenessKind::Bound));
        assert_eq!(snap[0].host.as_deref(), Some("moltar"));
    }

    /// The single most important test in the lane: a `bound` row persisted
    /// by a prior process must NOT come back live when the next process's
    /// refresh sees an empty source snapshot (the PeerRegistry a fresh
    /// kernel starts with). This is the restart-shaped case the whole design
    /// turns on.
    #[test]
    fn a_restart_shaped_refresh_from_empty_sources_drops_stale_bound_rows() {
        let (db, ctx) = db_with_context();
        let store = RosterStore::new(db.clone());
        let entity = RosterEntity::Context(ctx);

        // "Before restart": a peer was attached and reconciled in.
        store
            .reconcile("peer_registry", LivenessKind::Bound, &[bound_row("win-a", entity, 100)], 100)
            .unwrap();
        assert_eq!(store.snapshot().unwrap().len(), 1, "sanity: the row landed");

        // "Restart": a fresh RosterStore over the SAME kernel.db (the
        // persisted rows survive; a real process restart would also mint a
        // fresh, empty PeerRegistry — modeled here directly as an empty
        // snapshot, which is exactly what the fresh registry will report).
        let store_after_restart = RosterStore::new(db);
        assert!(
            store_after_restart.refreshed_at().is_none(),
            "a freshly constructed store must not claim to be refreshed yet"
        );

        // The boot refresh runs against the real (post-restart) source
        // picture: no peers attached yet.
        let removed = store_after_restart
            .reconcile("peer_registry", LivenessKind::Bound, &[], 200)
            .unwrap();
        assert_eq!(removed, vec!["win-a".to_string()]);

        let snap = store_after_restart.snapshot().unwrap();
        assert!(snap.is_empty(), "a stale bound row must not survive a refresh from an empty source");
    }

    /// `recent` presence must NOT be pruned merely for falling stale — only
    /// a `bound` source's absence means "truly disconnected". A `recent`
    /// row's continued presence (with `live=false`) is itself the honest
    /// "last seen" answer.
    #[test]
    fn a_recent_row_survives_going_non_live_across_a_refresh() {
        let (db, ctx) = db_with_context();
        let store = RosterStore::new(db);
        let entity = RosterEntity::Context(ctx);
        let mut row = bound_row("ctx-activity", entity, 100);
        row.live = true;
        store.reconcile("context_activity", LivenessKind::Recent, &[row.clone()], 100).unwrap();

        // Next refresh: same entity still included (contexts aren't pruned
        // just for going idle), but now outside the caller's recency window.
        let mut stale = row;
        stale.live = false;
        let removed = store
            .reconcile("context_activity", LivenessKind::Recent, &[stale], 5_000)
            .unwrap();
        assert!(removed.is_empty(), "an idle-but-still-existing context must not be pruned");

        let snap = store.snapshot().unwrap();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].live, Some(false), "liveness must reflect the latest refresh, not the first one");
    }

    /// `recorded_at` — never a foreign clock — governs what the view shows
    /// as current. A wildly skewed `observed_at` (far future or far past)
    /// must not perturb the stored `recorded_at`/ordering.
    #[test]
    fn observed_at_skew_never_leaks_into_recorded_at() {
        let (db, ctx) = db_with_context();
        let store = RosterStore::new(db);
        let entity = RosterEntity::Context(ctx);
        let mut row = bound_row("win-a", entity, 100);
        // The reporting source's clock is absurdly far in the future.
        row.observed_at = Some(9_999_999_999_999);
        store.reconcile("peer_registry", LivenessKind::Bound, &[row], 500).unwrap();

        let snap = store.snapshot().unwrap();
        assert_eq!(snap[0].recorded_at, Some(500), "recorded_at must be the kernel's own clock");
        assert_eq!(snap[0].observed_at, Some(9_999_999_999_999), "observed_at is carried, never trusted for ordering");
    }

    #[test]
    fn generation_bumps_on_reconcile_and_on_status_write() {
        let (db, ctx) = db_with_context();
        let store = RosterStore::new(db);
        let entity = RosterEntity::Context(ctx);
        let g0 = store.generation();

        store.reconcile("peer_registry", LivenessKind::Bound, &[bound_row("win-a", entity, 1)], 1).unwrap();
        let g1 = store.generation();
        assert!(g1 > g0, "reconcile must bump the generation");

        store
            .write_status(entity, None, Some("heads down"), Availability::Dnd, None, 2)
            .unwrap();
        let g2 = store.generation();
        assert!(g2 > g1, "a status write must bump the generation");
    }

    #[test]
    fn mark_refreshed_records_the_boot_stamp_and_bumps_generation() {
        let (db, _ctx) = db_with_context();
        let store = RosterStore::new(db);
        assert!(store.refreshed_at().is_none());
        let g0 = store.generation();
        store.mark_refreshed(1_000);
        assert_eq!(store.refreshed_at(), Some(1_000));
        assert!(store.generation() > g0);
    }

    /// Availability round-trips all four states through the Rust API and
    /// rejects anything else at parse time (the schema's own CHECK is
    /// exercised separately in `kernel_db.rs`'s tests).
    #[test]
    fn availability_round_trips_all_four_states() {
        for a in [Availability::Active, Availability::Idle, Availability::Away, Availability::Dnd] {
            assert_eq!(Availability::parse(a.as_str()), Some(a));
        }
        assert_eq!(Availability::parse("sideways"), None);
        assert_eq!(Availability::parse("locked"), None, "platform vocabulary must never parse");
    }

    #[test]
    fn liveness_kind_round_trips_and_rejects_unknown() {
        for k in [LivenessKind::Bound, LivenessKind::Recent, LivenessKind::Attested] {
            assert_eq!(LivenessKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(LivenessKind::parse("heard"), None, "the reserved fourth kind has no v1 producer and must not parse");
    }

    #[test]
    fn status_write_reads_back_and_updates_in_place() {
        let (db, ctx) = db_with_context();
        let store = RosterStore::new(db);
        let entity = RosterEntity::Context(ctx);
        store
            .write_status(entity, Some("agent"), Some("building slice 3"), Availability::Active, Some(10), 10)
            .unwrap();
        store
            .reconcile("peer_registry", LivenessKind::Bound, &[bound_row("win-a", entity, 10)], 10)
            .unwrap();

        let snap = store.snapshot().unwrap();
        assert_eq!(snap[0].status_text.as_deref(), Some("building slice 3"));
        assert_eq!(snap[0].availability, Some(Availability::Active));

        store
            .write_status(entity, None, Some("done"), Availability::Idle, Some(20), 20)
            .unwrap();
        let snap = store.snapshot().unwrap();
        assert_eq!(snap[0].status_text.as_deref(), Some("done"), "status is one row per entity, updated in place");
        assert_eq!(snap[0].availability, Some(Availability::Idle));
    }

    #[test]
    fn a_source_asserted_context_that_the_kernel_never_minted_is_refused() {
        let (db, _ctx) = db_with_context();
        let store = RosterStore::new(db);
        let phantom = RosterEntity::Context(ContextId::new());
        let err = store
            .reconcile("peer_registry", LivenessKind::Bound, &[bound_row("win-a", phantom, 1)], 1)
            .unwrap_err();
        assert!(
            matches!(err, KernelDbError::Db(_)),
            "expected the schema trigger to fire as a raw SQLite error, got {err:?}"
        );
    }
}
