//! Uniform artifact authorization seam and pin-safe CAS mark-and-sweep GC.
//!
//! Every caller-facing byte read route (`kj artifact`, `kj cas`, `/v/cas` shell
//! reads, SFTP, RPC `Vfs`, `Audio.readAudioConfig`, `kaishd` remote staging,
//! and turn media hydration) funnels through this seam and its `KernelDb`
//! counterpart so a private artifact digest can never leak across scopes by
//! raw CAS hash.

use std::collections::{HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use kaijutsu_cas::{ContentHash, ContentStore};

use crate::kernel::Kernel;
use crate::kernel_db::{
    ArtifactOperation, ArtifactReader, CAS_READS_RAW_WINDOW_MS, CasHashAuth, CasRead, CasReadStop,
    CasReadsCompactionReport, KernelDb, KernelDbResult,
};
use crate::vfs::{FileType, SnapshotNode, SnapshotResult, VfsError, VfsOps, VfsResult};

/// Default grace window protecting newly written / in-flight CAS objects from
/// concurrent mark-and-sweep GC (5 minutes).
pub const DEFAULT_GC_GRACE_SECS: u64 = 300;

/// Single kernel-owned `(revision_or_hash, reader, operation)` authorization
/// target.
#[derive(Debug, Clone, Copy)]
pub enum ByteTarget<'a> {
    /// A specific immutable artifact revision (`artifact:<id>@<n>`).
    Revision { artifact_id: &'a str, rev: i64 },
    /// A raw CAS content digest (`/v/cas/<ab>/<hash>`, `kj cas get <hash>`, …).
    RawHash(&'a str),
}

/// Evaluate `(revision_or_hash, reader, operation)` uniformly against `db`.
/// Fails closed on every DB error.
pub fn authorize(
    db: &KernelDb,
    target: ByteTarget<'_>,
    reader: &ArtifactReader,
    op: ArtifactOperation,
) -> KernelDbResult<bool> {
    match target {
        ByteTarget::Revision { artifact_id, rev } => {
            db.authorize_artifact_revision(artifact_id, rev, reader, op)
        }
        ByteTarget::RawHash(hash) => match op {
            ArtifactOperation::Read | ArtifactOperation::Info | ArtifactOperation::List => {
                Ok(db.authorize_cas_hash(hash, reader)? == CasHashAuth::Allowed)
            }
            _ => Ok(false),
        },
    }
}

/// Decide and record a caller-facing CAS read through the unified seam.
pub fn admit_cas_read(db: &KernelDb, read: &CasRead<'_>) -> Result<(), CasReadStop> {
    db.cas_read_allowed(read)
}

/// Lexically normalize a VFS path (collapsing `//`, `.`, `..` against `/`) so
/// noncanonical spellings like `//v/cas`, `/v/.`, or `/a/../v/cas` resolve to
/// the exact mount path.
pub fn normalize_vfs_path(path: &Path) -> PathBuf {
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(c) => parts.push(c.to_os_string()),
        }
    }
    let mut out = PathBuf::from("/");
    for part in parts {
        out.push(part);
    }
    out
}

/// True if the lexically normalized `path` can reach `/v/cas` (either inside
/// `/v/cas`, `/v`, or `/`).
pub fn path_may_reach_cas(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw == kaijutsu_types::paths::CAS_ROOT
        || raw.starts_with(&format!("{}/", kaijutsu_types::paths::CAS_ROOT))
    {
        return true;
    }
    let norm = normalize_vfs_path(path);
    let s = norm.to_string_lossy();
    s == "/"
        || s == "/v"
        || s == kaijutsu_types::paths::CAS_ROOT
        || s.starts_with(&format!("{}/", kaijutsu_types::paths::CAS_ROOT))
}

/// Produce a VFS snapshot that filters unauthorized `/v/cas` leaves **before**
/// spending `max_entries` budget, so noncanonical paths (`//v/cas`, `/v/.`,
/// `/a/../v/cas`) cannot bypass filtering or leak truncation oracles.
pub async fn filtered_vfs_snapshot(
    kernel: &Kernel,
    raw_path: &Path,
    max_depth: u32,
    max_entries: u32,
    reader: &ArtifactReader,
) -> VfsResult<SnapshotResult> {
    if let Some(hash) = crate::vfs::cas_object_at(raw_path) {
        let allowed = kernel
            .kernel_db()
            .lock()
            .can_read_cas_hash(hash.as_str(), reader)
            .map_err(|e| VfsError::Other(format!("artifact authorization failed: {e}")))?;
        if !allowed {
            return Err(VfsError::not_found(raw_path.display().to_string()));
        }
    }
    if !path_may_reach_cas(raw_path) {
        return kernel.snapshot(raw_path, max_depth, max_entries).await;
    }

    let norm = normalize_vfs_path(raw_path);
    let vfs = kernel.vfs();
    let root_attr = vfs.getattr(&norm).await?;
    let mut remaining = max_entries.max(1);
    let mut truncated = false;
    let root = build_filtered_snapshot_node(
        vfs.as_ref(),
        kernel.kernel_db(),
        reader,
        &norm,
        &root_attr,
        0,
        max_depth,
        &mut remaining,
        &mut truncated,
    )
    .await?;
    let generation = root_attr.generation;
    Ok(SnapshotResult {
        root,
        generation,
        truncated,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_filtered_snapshot_node<'a>(
    vfs: &'a dyn VfsOps,
    db: &'a parking_lot::Mutex<KernelDb>,
    reader: &'a ArtifactReader,
    path: &'a Path,
    attr: &'a crate::vfs::FileAttr,
    depth: u32,
    max_depth: u32,
    remaining: &'a mut u32,
    truncated: &'a mut bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = VfsResult<SnapshotNode>> + Send + 'a>> {
    Box::pin(async move {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_string());
        let mtime_secs = attr
            .mtime
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut node = SnapshotNode {
            name,
            kind: attr.kind,
            size: attr.size,
            mtime_secs,
            child_count: 0,
            ignored: false,
            children: Vec::new(),
            generation: attr.generation,
            truncated_here: false,
            denied: false,
        };
        if attr.kind != FileType::Directory || depth >= max_depth {
            return Ok(node);
        }
        let entries = match vfs.readdir(path).await {
            Ok(e) => e,
            Err(VfsError::PermissionDenied(_)) => {
                node.denied = true;
                return Ok(node);
            }
            Err(e) => return Err(e),
        };
        for entry in entries {
            let child_path = path.join(&entry.name);
            // Filter unauthorized `/v/cas` leaves BEFORE spending entry budget.
            if let Some(hash) = crate::vfs::cas_object_at(&child_path) {
                let allowed = db
                    .lock()
                    .can_read_cas_hash(hash.as_str(), reader)
                    .map_err(|e| VfsError::Other(format!("artifact authorization failed: {e}")))?;
                if !allowed {
                    continue;
                }
            }
            if *remaining == 0 {
                node.truncated_here = true;
                *truncated = true;
                break;
            }
            *remaining -= 1;
            let child_attr = match vfs.getattr(&child_path).await {
                Ok(a) => a,
                Err(VfsError::NotFound(_)) => continue,
                Err(VfsError::PermissionDenied(_)) => {
                    node.children.push(SnapshotNode {
                        name: entry.name,
                        kind: entry.kind,
                        size: 0,
                        mtime_secs: 0,
                        child_count: 0,
                        ignored: false,
                        children: Vec::new(),
                        generation: 0,
                        truncated_here: false,
                        denied: true,
                    });
                    continue;
                }
                Err(e) => return Err(e),
            };
            let child_node = build_filtered_snapshot_node(
                vfs,
                db,
                reader,
                &child_path,
                &child_attr,
                depth + 1,
                max_depth,
                remaining,
                truncated,
            )
            .await?;
            node.children.push(child_node);
        }
        node.child_count = node.children.len() as u32;
        Ok(node)
    })
}

/// Transitively follow inner CAS digests referenced by live `CLIP_MIME`
/// (`media`) and `SNAPSHOT_MIME` (`parts[*].hash`) JSON manifests.
pub(crate) fn expand_transitive_cas_roots(
    cas: &kaijutsu_cas::FileStore,
    live_roots: &mut HashSet<String>,
) {
    let mut queue: VecDeque<String> = live_roots.iter().cloned().collect();
    while let Some(hash_str) = queue.pop_front() {
        let Ok(hash) = ContentHash::from_str_checked(&hash_str) else {
            continue;
        };
        let Ok(Some(meta)) = cas.inspect(&hash) else {
            continue;
        };
        if meta.mime_type != kaijutsu_audio::CLIP_MIME
            && meta.mime_type != crate::kj::audio_capture::SNAPSHOT_MIME
        {
            continue;
        }
        let Ok(Some(bytes)) = cas.retrieve(&hash) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let mut push_hash = |s: &str| {
            if let Ok(parsed) = ContentHash::from_str_checked(s) {
                let s = parsed.to_string();
                if live_roots.insert(s.clone()) {
                    queue.push_back(s);
                }
            }
        };
        if let Some(media) = val.get("media").and_then(|v| v.as_str()) {
            push_hash(media);
        }
        if let Some(parts) = val.get("parts").and_then(|v| v.as_array()) {
            for part in parts {
                if let Some(h) = part.get("hash").and_then(|v| v.as_str()) {
                    push_hash(h);
                }
            }
        }
    }
}

/// Result of a pin-safe mark-and-sweep CAS GC pass (`kj cas gc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasGcReport {
    pub dry_run: bool,
    pub grace_secs: u64,
    pub scanned_objects: usize,
    pub kept_live_roots: usize,
    pub kept_within_grace: usize,
    pub candidate_hashes: Vec<String>,
    pub candidate_bytes: u64,
    pub removed_objects: usize,
    pub removed_bytes: u64,
    pub reads_compaction: Option<CasReadsCompactionReport>,
}

/// Run pin-safe mark-and-sweep CAS garbage collection.
///
/// Walks every live root before nominating any candidate:
/// - live block media & `/v/cas` references in `blocks`/`block_chunks`/`block_payloads`
/// - live `hyoushigi::Timeline` references (context and track timelines)
/// - `council_evidence` rows
/// - all active `artifact_pins` (`keep`, `ask`, `evidence`)
/// - uncollected `artifact_revisions` (durable classes, active grants, live
///   owning contexts, or within `grace_secs`)
/// - concurrent-write grace window on object file `mtime`
///
/// When `dry_run` is `true`, nothing is deleted and `cas_reads` is untouched.
/// When `dry_run` is `false`, each candidate is re-verified under the `KernelDb`
/// lock immediately before removal so a concurrent publication cannot lose its
/// blob, and `cas_reads` rows older than 7 days are rolled up into
/// `cas_reads_hourly` when `compact_reads` is `true`.
pub fn run_cas_gc(
    kernel: &Kernel,
    dry_run: bool,
    grace_secs: u64,
    compact_reads: bool,
) -> Result<CasGcReport, String> {
    let cas = kernel.cas();
    let objects = cas
        .list_objects()
        .map_err(|e| format!("failed to scan CAS objects: {e}"))?;
    let now_sys = SystemTime::now();
    let now_ms = kaijutsu_types::now_millis() as i64;
    let grace = Duration::from_secs(grace_secs);
    let grace_ms = i64::try_from(grace_secs.saturating_mul(1000)).unwrap_or(i64::MAX);

    // Phase 1: collect all live roots (timelines + DB + transitive clip/snapshot refs).
    let mut live_roots: HashSet<String> = kernel
        .all_live_timeline_cas_hashes()
        .into_iter()
        .map(|h| h.to_string())
        .collect();
    {
        let db = kernel.kernel_db().lock();
        let db_roots = db
            .collect_db_live_cas_hashes(grace_ms, now_ms)
            .map_err(|e| format!("failed to collect live CAS roots from database: {e}"))?;
        live_roots.extend(db_roots);
    }
    expand_transitive_cas_roots(cas, &mut live_roots);

    let mut kept_live_roots = 0usize;
    let mut kept_within_grace = 0usize;
    let mut candidates = Vec::new();
    let mut candidate_bytes = 0u64;

    for obj in &objects {
        let h = obj.hash.as_str();
        if live_roots.contains(h) {
            kept_live_roots += 1;
            continue;
        }
        if grace_secs > 0 {
            let within_grace = match obj.modified {
                Some(mtime) => match now_sys.duration_since(mtime) {
                    Ok(age) => age < grace,
                    // Future mtime (clock skew) -> conservatively treat as within grace.
                    Err(_) => true,
                },
                // Unknown mtime -> conservatively skip when grace_secs > 0.
                None => true,
            };
            if within_grace {
                kept_within_grace += 1;
                continue;
            }
        }
        candidate_bytes = candidate_bytes.saturating_add(obj.size_bytes);
        candidates.push((obj.hash.clone(), obj.size_bytes));
    }

    let candidate_hashes: Vec<String> = candidates.iter().map(|(h, _)| h.to_string()).collect();

    if dry_run {
        return Ok(CasGcReport {
            dry_run: true,
            grace_secs,
            scanned_objects: objects.len(),
            kept_live_roots,
            kept_within_grace,
            candidate_hashes,
            candidate_bytes,
            removed_objects: 0,
            removed_bytes: 0,
            reads_compaction: None,
        });
    }

    // Phase 2: re-verify roots AND mtime grace under KernelDb lock right before
    // removing each object so a concurrent commit or dedup-hit publication
    // between scan and sweep can never lose its blob.
    let mut removed_objects = 0usize;
    let mut removed_bytes = 0u64;
    let reads_compaction;
    {
        let db = kernel.kernel_db().lock();
        let fresh_now_sys = SystemTime::now();
        let fresh_now_ms = kaijutsu_types::now_millis() as i64;
        let mut fresh_roots = db
            .collect_db_live_cas_hashes(grace_ms, fresh_now_ms)
            .map_err(|e| format!("failed to re-verify live CAS roots before sweep: {e}"))?;
        for h in kernel.all_live_timeline_cas_hashes() {
            fresh_roots.insert(h.to_string());
        }
        expand_transitive_cas_roots(cas, &mut fresh_roots);

        for (hash, size) in &candidates {
            if fresh_roots.contains(hash.as_str()) {
                continue;
            }
            if grace_secs > 0 {
                let within_grace = match cas
                    .path(hash)
                    .and_then(|p| std::fs::metadata(p).ok())
                    .and_then(|m| m.modified().ok())
                {
                    Some(mtime) => match fresh_now_sys.duration_since(mtime) {
                        Ok(age) => age < grace,
                        Err(_) => true,
                    },
                    None => true,
                };
                if within_grace {
                    continue;
                }
            }
            if cas
                .remove(hash)
                .map_err(|e| format!("failed to remove CAS object {hash}: {e}"))?
            {
                removed_objects += 1;
                removed_bytes = removed_bytes.saturating_add(*size);
            }
        }

        reads_compaction = if compact_reads {
            let cutoff = fresh_now_ms.saturating_sub(CAS_READS_RAW_WINDOW_MS);
            Some(
                db.compact_cas_reads(cutoff)
                    .map_err(|e| format!("failed to compact cas_reads: {e}"))?,
            )
        } else {
            None
        };
    }

    Ok(CasGcReport {
        dry_run: false,
        grace_secs,
        scanned_objects: objects.len(),
        kept_live_roots,
        kept_within_grace,
        candidate_hashes,
        candidate_bytes,
        removed_objects,
        removed_bytes,
        reads_compaction,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_db::{
        ArtifactPinKind, ArtifactRef, ArtifactSourceKind, CharacterRow, ContextRow, GrantMode,
        GrantScope, NewArtifactOrigin, PersistedAttachment, PersistedTrack, PutArtifactParams,
        RestoreArtifactParams, RetentionClass, UpdateArtifactParams,
    };
    use kaijutsu_cas::{ContentHash, ContentStore};
    use kaijutsu_types::{ContextId, ContextState, PrincipalId};

    fn make_char(db: &KernelDb, name: &str, root: bool) -> PrincipalId {
        let p = PrincipalId::new();
        db.insert_character(&CharacterRow {
            principal_id: p,
            name: name.into(),
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root,
            root_ctx: None,
            rc_dir: None,
            console_ctx: None,
            mcp_hub_ctx: None,
        })
        .unwrap();
        p
    }

    fn make_ctx(
        db: &KernelDb,
        label: &str,
        performer: PrincipalId,
        supervisor: Option<ContextId>,
    ) -> ContextId {
        let id = ContextId::new();
        let ws_id = db.get_or_create_default_workspace(performer).unwrap();
        db.insert_document(&crate::kernel_db::DocumentRow {
            document_id: id,
            workspace_id: ws_id,
            doc_kind: kaijutsu_types::DocKind::Conversation,
            language: None,
            path: None,
            created_at: 1,
            created_by: performer,
        })
        .unwrap();
        let row = ContextRow {
            context_id: id,
            label: Some(label.into()),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: 1,
            created_by: performer,
            forked_from: supervisor,
            fork_kind: None,
            archived_at: None,
            workspace_id: None,
            preset_id: None,
            concluded_at: None,
            last_activity_at: Some(1),
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: Some(performer),
            supervisor_ctx: supervisor,
            persona: None,
            board_id: None,
        };
        db.insert_context(&row).unwrap();
        id
    }

    fn reader(p: PrincipalId, ctx: Option<ContextId>, owner_key: bool) -> ArtifactReader {
        ArtifactReader {
            requester: p,
            performer: p,
            context: ctx,
            owner_user_key: owner_key,
        }
    }

    fn origin(actor: PrincipalId, ctx: Option<ContextId>, kind: ArtifactSourceKind) -> NewArtifactOrigin {
        NewArtifactOrigin {
            actor_id: actor,
            requester_id: actor,
            context_id: ctx,
            block_key: None,
            turn_id: None,
            tool_call_key: None,
            source_kind: kind,
            source_path: None,
        }
    }

    #[test]
    fn migration_is_idempotent_on_reopen_and_upgrades_pre_artifact_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kernel.db");
        {
            let db = KernelDb::open(&db_path).unwrap();
            // Simulate a database from before these tables by dropping them.
            db.conn_for_ledger()
                .execute_batch(
                    "DROP TABLE artifact_collection_grants;
                     DROP TABLE artifact_pins;
                     DROP TABLE artifact_grants;
                     DROP TABLE artifact_origins;
                     DROP TABLE artifact_revisions;
                     DROP TABLE artifacts;
                     DROP TABLE cas_reads_hourly;",
                )
                .unwrap();
        }
        // Reopen twice: first upgrades, second is a clean no-op.
        for _ in 0..2 {
            let db = KernelDb::open(&db_path).unwrap();
            for tbl in [
                "artifacts",
                "artifact_revisions",
                "artifact_origins",
                "artifact_grants",
                "artifact_pins",
                "artifact_collection_grants",
                "cas_reads_hourly",
            ] {
                let exists: bool = db
                    .conn_for_ledger()
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                        [tbl],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(exists, "table {tbl} must exist after migration");
            }
        }
    }

    #[test]
    fn lifecycle_put_update_conflict_restore_and_forward_only_follow_grants() {
        let db = KernelDb::temporary().unwrap();
        let alice = make_char(&db, "alice", false);
        let bob = make_char(&db, "bob", false);
        let owner = make_char(&db, "owner", true);
        let ctx_a = make_ctx(&db, "work-a", alice, None);
        let ctx_b = make_ctx(&db, "work-b", bob, None);

        let h1 = ContentHash::from_data(b"draft v1").to_string();
        let h2 = ContentHash::from_data(b"draft v2").to_string();
        let h3 = ContentHash::from_data(b"draft v3").to_string();

        // Put @1 (private by default).
        let (art, r1) = db
            .create_artifact(PutArtifactParams {
                artifact_id: None,
                subject: "Architecture draft".into(),
                filename: Some("arch.md".into()),
                retention_class: RetentionClass::SessionWork,
                content_hash: h1.clone(),
                mime_type: "text/markdown".into(),
                size_bytes: 8,
                note: Some("initial".into()),
                request_key: Some("rk-put-1".into()),
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Put),
            })
            .unwrap();
        assert_eq!(art.current_rev, 1);
        assert_eq!(r1.rev, 1);

        // Private by default: alice in ctx_a can read, bob in ctx_b cannot, owner can audit.
        let r_alice = reader(alice, Some(ctx_a), false);
        let r_bob = reader(bob, Some(ctx_b), false);
        let r_owner = reader(owner, None, true);
        assert!(authorize(&db, ByteTarget::RawHash(&h1), &r_alice, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&h1), &r_bob, ArtifactOperation::Read).unwrap());
        assert!(authorize(&db, ByteTarget::RawHash(&h1), &r_owner, ArtifactOperation::Read).unwrap());

        // Update @1 -> @2.
        let (_, r2) = db
            .update_artifact(UpdateArtifactParams {
                artifact_id: art.artifact_id.clone(),
                base_rev: 1,
                content_hash: h2.clone(),
                mime_type: "text/markdown".into(),
                size_bytes: 8,
                note: Some("rev 2".into()),
                request_key: Some("rk-upd-2".into()),
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Update),
            })
            .unwrap();
        assert_eq!(r2.rev, 2);

        // Idempotent retry with same request_key returns @2 without creating @3.
        let (_, r2_again) = db
            .update_artifact(UpdateArtifactParams {
                artifact_id: art.artifact_id.clone(),
                base_rev: 1,
                content_hash: h2.clone(),
                mime_type: "text/markdown".into(),
                size_bytes: 8,
                note: Some("rev 2".into()),
                request_key: Some("rk-upd-2".into()),
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Update),
            })
            .unwrap();
        assert_eq!(r2_again.rev, 2);

        // Wrong base_rev fails with conflict.
        let conflict = db
            .update_artifact(UpdateArtifactParams {
                artifact_id: art.artifact_id.clone(),
                base_rev: 1,
                content_hash: h3.clone(),
                mime_type: "text/markdown".into(),
                size_bytes: 8,
                note: None,
                request_key: None,
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Update),
            })
            .unwrap_err();
        assert!(conflict.to_string().contains("conflict"), "{conflict}");

        // Grant `follow` to ctx_b starting at rev 2.
        db.create_artifact_grant(
            &art.artifact_id,
            GrantMode::Follow,
            2,
            GrantScope::Context,
            &ctx_b.to_hex(),
            alice,
        )
        .unwrap();

        // Forward-only invariant: bob DENIED @1, ALLOWED @2!
        assert!(!authorize(&db, ByteTarget::Revision { artifact_id: &art.artifact_id, rev: 1 }, &r_bob, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&h1), &r_bob, ArtifactOperation::Read).unwrap());
        assert!(authorize(&db, ByteTarget::Revision { artifact_id: &art.artifact_id, rev: 2 }, &r_bob, ArtifactOperation::Read).unwrap());
        assert!(authorize(&db, ByteTarget::RawHash(&h2), &r_bob, ArtifactOperation::Read).unwrap());

        // Update @2 -> @3: follow grant automatically covers @3, still denies @1.
        let (_, r3) = db
            .update_artifact(UpdateArtifactParams {
                artifact_id: art.artifact_id.clone(),
                base_rev: 2,
                content_hash: h3.clone(),
                mime_type: "text/markdown".into(),
                size_bytes: 8,
                note: Some("rev 3".into()),
                request_key: None,
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Update),
            })
            .unwrap();
        assert_eq!(r3.rev, 3);
        assert!(authorize(&db, ByteTarget::Revision { artifact_id: &art.artifact_id, rev: 3 }, &r_bob, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::Revision { artifact_id: &art.artifact_id, rev: 1 }, &r_bob, ArtifactOperation::Read).unwrap());

        // History for bob shows ONLY @2 and @3 (never @1!).
        let bob_hist = db.artifact_history_for_reader(&art.artifact_id, &r_bob).unwrap();
        assert_eq!(bob_hist.iter().map(|r| r.rev).collect::<Vec<_>>(), vec![2, 3]);

        // Restore @1 writes new @4 reusing h1's bytes!
        let (art4, r4) = db
            .restore_artifact(RestoreArtifactParams {
                artifact_id: art.artifact_id.clone(),
                source_rev: 1,
                note: Some("back to v1".into()),
                request_key: None,
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Restore),
            })
            .unwrap();
        assert_eq!(art4.current_rev, 4);
        assert_eq!(r4.rev, 4);
        assert_eq!(r4.content_hash, h1);
        assert_eq!(r4.restored_from_rev, Some(1));
        // Now bob CAN read @4 (since 4 >= 2) and therefore h1 via @4, while @1 itself remains denied!
        assert!(!authorize(&db, ByteTarget::Revision { artifact_id: &art.artifact_id, rev: 1 }, &r_bob, ArtifactOperation::Read).unwrap());
        assert!(authorize(&db, ByteTarget::Revision { artifact_id: &art.artifact_id, rev: 4 }, &r_bob, ArtifactOperation::Read).unwrap());
        assert!(authorize(&db, ByteTarget::RawHash(&h1), &r_bob, ArtifactOperation::Read).unwrap());
    }

    #[test]
    fn latest_ref_never_silently_substitutes_older_granted_revision() {
        let db = KernelDb::temporary().unwrap();
        let alice = make_char(&db, "alice", false);
        let bob = make_char(&db, "bob", false);
        let ctx_a = make_ctx(&db, "ctx-a", alice, None);
        let ctx_b = make_ctx(&db, "ctx-b", bob, None);

        let h1 = ContentHash::from_data(b"rev-one").to_string();
        let h2 = ContentHash::from_data(b"rev-two").to_string();
        let (art, _) = db
            .create_artifact(PutArtifactParams {
                artifact_id: None,
                subject: "Spec".into(),
                filename: None,
                retention_class: RetentionClass::SessionWork,
                content_hash: h1,
                mime_type: "text/plain".into(),
                size_bytes: 7,
                note: None,
                request_key: None,
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Put),
            })
            .unwrap();
        db.create_artifact_grant(
            &art.artifact_id,
            GrantMode::ThisRevision,
            1,
            GrantScope::Context,
            &ctx_b.to_hex(),
            alice,
        )
        .unwrap();
        db.update_artifact(UpdateArtifactParams {
            artifact_id: art.artifact_id.clone(),
            base_rev: 1,
            content_hash: h2,
            mime_type: "text/plain".into(),
            size_bytes: 7,
            note: None,
            request_key: None,
            origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Update),
        })
        .unwrap();

        let r_bob = reader(bob, Some(ctx_b), false);
        // `artifact:<id>@1` works.
        let pinned = format!("artifact:{}@1", art.artifact_id);
        let (_, rev1) = db
            .resolve_and_authorize_artifact(&pinned, &r_bob, ArtifactOperation::Read)
            .unwrap();
        assert_eq!(rev1.rev, 1);

        // `artifact:<id>` (latest = @2) MUST be refused opaquely, NEVER silently returning @1!
        let latest = format!("artifact:{}", art.artifact_id);
        let err = db
            .resolve_and_authorize_artifact(&latest, &r_bob, ArtifactOperation::Read)
            .unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn scope_presets_multi_artifact_dedup_revoke_and_owner_audit() {
        let db = KernelDb::temporary().unwrap();
        let sup_p = make_char(&db, "sup", false);
        let worker_p = make_char(&db, "worker", false);
        let outsider_p = make_char(&db, "outsider", false);
        let musician_p = make_char(&db, "musician", false);
        let curator_p = make_char(&db, "curator", false);
        let owner_p = make_char(&db, "owner", true);

        let sup_ctx = make_ctx(&db, "sup", sup_p, None);
        let child_ctx = make_ctx(&db, "child", worker_p, Some(sup_ctx));
        let outsider_ctx = make_ctx(&db, "outsider", outsider_p, None);
        let musician_ctx = make_ctx(&db, "musician", musician_p, None);
        let curator_ctx = make_ctx(&db, "curator", curator_p, None);

        db.upsert_track(&PersistedTrack {
            track_id: "jam".into(),
            period_ms: 500,
            beats_per_phrase: 32,
            playhead_tick: None,
            playing: false,
            score_context_id: None,
            clock_kind: "system".into(),
        })
        .unwrap();
        db.upsert_attachment(&PersistedAttachment {
            track_id: "jam".into(),
            context_id: musician_ctx,
            wakeup_every: 32,
            rotate_every_phrases: None,
            ooda_armed: true,
        })
        .unwrap();
        db.grant_collection_access("drums", curator_p, owner_p).unwrap();

        let shared_hash = ContentHash::from_data(b"dedup-bytes").to_string();
        let (art_a, _) = db
            .create_artifact(PutArtifactParams {
                artifact_id: None,
                subject: "Private A".into(),
                filename: None,
                retention_class: RetentionClass::SessionWork,
                content_hash: shared_hash.clone(),
                mime_type: "text/plain".into(),
                size_bytes: 11,
                note: None,
                request_key: None,
                origin: origin(sup_p, Some(sup_ctx), ArtifactSourceKind::Put),
            })
            .unwrap();
        let (art_b, _) = db
            .create_artifact(PutArtifactParams {
                artifact_id: None,
                subject: "Shared B".into(),
                filename: None,
                retention_class: RetentionClass::SessionWork,
                content_hash: shared_hash.clone(),
                mime_type: "text/plain".into(),
                size_bytes: 11,
                note: None,
                request_key: None,
                origin: origin(sup_p, Some(sup_ctx), ArtifactSourceKind::Put),
            })
            .unwrap();

        let r_child = reader(worker_p, Some(child_ctx), false);
        let r_out = reader(outsider_p, Some(outsider_ctx), false);
        let r_mus = reader(musician_p, Some(musician_ctx), false);
        let r_cur = reader(curator_p, Some(curator_ctx), false);
        let r_owner = reader(owner_p, None, true);
        let r_owner_without_key = reader(owner_p, None, false);

        // Before grants: only owner with verified key can audit; unverified key denied.
        assert!(authorize(&db, ByteTarget::RawHash(&shared_hash), &r_owner, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&shared_hash), &r_owner_without_key, ArtifactOperation::Read).unwrap());
        for r in [&r_child, &r_out, &r_mus, &r_cur] {
            assert!(!authorize(&db, ByteTarget::RawHash(&shared_hash), r, ArtifactOperation::Read).unwrap());
        }

        // Grant art_b to supervisor_tree(sup_ctx): child can read raw hash via art_b even though art_a is private!
        let g_tree = db
            .create_artifact_grant(&art_b.artifact_id, GrantMode::ThisRevision, 1, GrantScope::SupervisorTree, &sup_ctx.to_hex(), sup_p)
            .unwrap();
        assert!(authorize(&db, ByteTarget::RawHash(&shared_hash), &r_child, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&shared_hash), &r_out, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::Revision { artifact_id: &art_a.artifact_id, rev: 1 }, &r_child, ArtifactOperation::Read).unwrap());

        // Track preset: musician attached to "jam" can read; outsider cannot.
        let g_track = db
            .create_artifact_grant(&art_b.artifact_id, GrantMode::ThisRevision, 1, GrantScope::Track, "jam", sup_p)
            .unwrap();
        assert!(authorize(&db, ByteTarget::RawHash(&shared_hash), &r_mus, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&shared_hash), &r_out, ArtifactOperation::Read).unwrap());

        // Collection preset: curator granted "drums" can read; outsider cannot.
        let g_coll = db
            .create_artifact_grant(&art_b.artifact_id, GrantMode::ThisRevision, 1, GrantScope::Collection, "drums", sup_p)
            .unwrap();
        assert!(authorize(&db, ByteTarget::RawHash(&shared_hash), &r_cur, ArtifactOperation::Read).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&shared_hash), &r_out, ArtifactOperation::Read).unwrap());

        // House preset: outsider with reads_cas=true can read; turning reads_cas off denies it.
        let g_house = db
            .create_artifact_grant(&art_b.artifact_id, GrantMode::ThisRevision, 1, GrantScope::House, "", sup_p)
            .unwrap();
        assert!(authorize(&db, ByteTarget::RawHash(&shared_hash), &r_out, ArtifactOperation::Read).unwrap());
        db.set_character_reads_cas(outsider_p, false).unwrap();
        assert!(!authorize(&db, ByteTarget::RawHash(&shared_hash), &r_out, ArtifactOperation::Read).unwrap());
        db.set_character_reads_cas(outsider_p, true).unwrap();

        // Revoke all grants -> every non-owner denied again.
        for gid in [g_tree.grant_id, g_track.grant_id, g_coll.grant_id, g_house.grant_id] {
            assert_eq!(db.revoke_artifact_grants(&art_b.artifact_id, Some(gid), None, None, sup_p).unwrap(), 1);
        }
        for r in [&r_child, &r_out, &r_mus, &r_cur] {
            assert!(!authorize(&db, ByteTarget::RawHash(&shared_hash), r, ArtifactOperation::Read).unwrap());
        }
        assert!(ArtifactRef::parse("artifact:abc@2").unwrap().rev == Some(2));
    }

    #[tokio::test]
    async fn pin_safe_gc_keeps_pinned_live_block_and_grace_blobs_and_preserves_shared_digest() {
        let kernel = Kernel::new_ephemeral("cas-gc-test").await;
        let cas = kernel.cas();

        // 1. Unreferenced old blob (eligible for GC when grace_secs = 0).
        let orphan_hash = cas.store(b"orphan-blob", "text/plain").unwrap();
        // 2. Shared digest backing TWO revisions: one unpinned expired, one pinned -> MUST BE KEPT!
        let shared_hash = cas.store(b"shared-pinned-blob", "text/plain").unwrap();
        // 3. Unpinned archived ephemeral artifact blob -> eligible for GC when past grace!
        let expired_ephemeral_hash = cas.store(b"old-spill-blob", "text/plain").unwrap();
        // 4. Live block media blob -> MUST BE KEPT!
        let live_block_hash = cas.store(b"live-block-image", "image/png").unwrap();

        let actor = PrincipalId::new();
        {
            let db = kernel.kernel_db().lock();
            let archived_ctx = make_ctx(&db, "archived-ctx", actor, None);
            db.conn_for_ledger()
                .execute(
                    "UPDATE contexts SET archived_at = 1 WHERE context_id = ?1",
                    rusqlite::params![archived_ctx.as_bytes().as_slice()],
                )
                .unwrap();

            // Unpinned archived ephemeral artifact with shared_hash.
            let (art_unpinned, _) = db
                .create_artifact(PutArtifactParams {
                    artifact_id: None,
                    subject: "Unpinned".into(),
                    filename: None,
                    retention_class: RetentionClass::EphemeralSpill,
                    content_hash: shared_hash.to_string(),
                    mime_type: "text/plain".into(),
                    size_bytes: 18,
                    note: None,
                    request_key: None,
                    origin: origin(actor, Some(archived_ctx), ArtifactSourceKind::Put),
                })
                .unwrap();
            // Second archived ephemeral artifact with SAME shared_hash, but PINNED!
            let (art_pinned, _) = db
                .create_artifact(PutArtifactParams {
                    artifact_id: None,
                    subject: "Pinned".into(),
                    filename: None,
                    retention_class: RetentionClass::EphemeralSpill,
                    content_hash: shared_hash.to_string(),
                    mime_type: "text/plain".into(),
                    size_bytes: 18,
                    note: None,
                    request_key: None,
                    origin: origin(actor, Some(archived_ctx), ArtifactSourceKind::Put),
                })
                .unwrap();
            db.create_artifact_pin(
                &art_pinned.artifact_id,
                Some(1),
                ArtifactPinKind::Keep,
                Some("keep for audit"),
                None,
                actor,
                None,
            )
            .unwrap();
            // Third archived ephemeral artifact with expired_ephemeral_hash (unpinned).
            let (art_expired, _) = db
                .create_artifact(PutArtifactParams {
                    artifact_id: None,
                    subject: "Expired spill".into(),
                    filename: None,
                    retention_class: RetentionClass::EphemeralSpill,
                    content_hash: expired_ephemeral_hash.to_string(),
                    mime_type: "text/plain".into(),
                    size_bytes: 14,
                    note: None,
                    request_key: None,
                    origin: origin(actor, Some(archived_ctx), ArtifactSourceKind::Put),
                })
                .unwrap();

            // Backdate revision timestamps so they are outside the grace window.
            for id in [&art_unpinned.artifact_id, &art_pinned.artifact_id, &art_expired.artifact_id] {
                db.conn_for_ledger()
                    .execute(
                        "UPDATE artifact_revisions SET created_at = 1 WHERE artifact_id = ?1",
                        rusqlite::params![id],
                    )
                    .unwrap();
            }

            // Plant a live media block referencing live_block_hash.
            let doc_id = ContextId::new();
            let ws_id = db.get_or_create_default_workspace(actor).unwrap();
            db.insert_document(&crate::kernel_db::DocumentRow {
                document_id: doc_id,
                workspace_id: ws_id,
                doc_kind: kaijutsu_types::DocKind::Conversation,
                language: None,
                path: None,
                created_at: 1,
                created_by: actor,
            })
            .unwrap();
            db.conn_for_ledger()
                .execute(
                    "INSERT INTO blocks
                        (document_id, principal_id, seq, order_key, role, kind, status,
                         content_type, task_status, char_len, created_at, updated_at)
                     VALUES (?1, ?2, 1, '0001', 'asset', 'text', 'done',
                             'application/x-kaijutsu-media', 'none', 32, 1, 1)",
                    rusqlite::params![doc_id.as_bytes().as_slice(), actor.as_bytes().as_slice()],
                )
                .unwrap();
            db.conn_for_ledger()
                .execute(
                    "INSERT INTO block_chunks (document_id, principal_id, seq, chunk_no, body)
                     VALUES (?1, ?2, 1, 0, ?3)",
                    rusqlite::params![
                        doc_id.as_bytes().as_slice(),
                        actor.as_bytes().as_slice(),
                        live_block_hash.to_string(),
                    ],
                )
                .unwrap();
        }

        // With default grace_secs = 300, newly written orphan files are protected by mtime grace!
        let graced = run_cas_gc(&kernel, true, 300, false).unwrap();
        assert!(graced.candidate_hashes.is_empty(), "fresh files must be protected by grace window: {graced:?}");
        assert_eq!(graced.kept_within_grace, 2, "orphan + expired_ephemeral within grace: {graced:?}");

        // Dry-run with grace_secs = 0 identifies orphan + expired_ephemeral without deleting anything.
        let dry = run_cas_gc(&kernel, true, 0, false).unwrap();
        assert_eq!(dry.removed_objects, 0);
        let cand: HashSet<&str> = dry.candidate_hashes.iter().map(String::as_str).collect();
        assert!(cand.contains(orphan_hash.as_str()), "{dry:?}");
        assert!(cand.contains(expired_ephemeral_hash.as_str()), "{dry:?}");
        assert!(!cand.contains(shared_hash.as_str()), "pinned shared digest must not be candidate");
        assert!(!cand.contains(live_block_hash.as_str()), "live block hash must not be candidate");
        assert!(cas.exists(&orphan_hash));

        // Real GC deletes ONLY the 2 candidates and preserves shared + live block blobs.
        let real = run_cas_gc(&kernel, false, 0, true).unwrap();
        assert_eq!(real.removed_objects, 2, "{real:?}");
        assert!(!cas.exists(&orphan_hash));
        assert!(!cas.exists(&expired_ephemeral_hash));
        assert!(cas.exists(&shared_hash), "shared digest with one pinned revision must survive");
        assert!(cas.exists(&live_block_hash), "live block media must survive");
    }

    #[test]
    fn cas_reads_compaction_rolls_up_7_day_old_rows_with_exact_counts() {
        let db = KernelDb::temporary().unwrap();
        let a = PrincipalId::new();
        let b = PrincipalId::new();
        let now_ms: i64 = 1_800_000_000_000;
        let hour_ms: i64 = 3_600_000;
        let old_h1 = ((now_ms - CAS_READS_RAW_WINDOW_MS - 3 * hour_ms) / hour_ms) * hour_ms;
        let old_h2 = old_h1 + hour_ms;
        let recent = now_ms - hour_ms; // inside 7-day window

        // Seed 5 old rows across 2 hours and 2 recent rows.
        let rows = [
            (old_h1 + 100, a, "kj cas get", 1i64),
            (old_h1 + 200, a, "kj cas get", 1),
            (old_h1 + 300, a, "kj cas get", 0),
            (old_h2 + 500, b, "sftp", 1),
            (old_h2 + 900, b, "sftp", 1),
            (recent, a, "kj cas get", 1),
            (recent + 10, b, "rpc vfs", 0),
        ];
        for (ts, perf, route, allowed) in rows {
            db.conn_for_ledger()
                .execute(
                    "INSERT INTO cas_reads (read_at, performer, requester, context_id, hash, route, allowed)
                     VALUES (?1, ?2, ?2, NULL, 'h', ?3, ?4)",
                    rusqlite::params![ts, perf.as_bytes().as_slice(), route, allowed],
                )
                .unwrap();
        }

        let cutoff = now_ms - CAS_READS_RAW_WINDOW_MS;
        let report = db.compact_cas_reads(cutoff).unwrap();
        assert_eq!(report.compacted_raw_rows, 5);
        assert_eq!(report.buckets_touched, 3);

        // Remaining raw rows == 2 (recent only).
        let raw_left = db.cas_reads(None, None, 100).unwrap();
        assert_eq!(raw_left.len(), 2);

        // Rolled-up hourly counts preserve exact total (5 rolled + 2 raw = 7).
        let hourly = db.cas_reads_hourly(None, 100).unwrap();
        let rolled_total: i64 = hourly.iter().map(|h| h.read_count).sum();
        assert_eq!(rolled_total, 5);
        assert_eq!(rolled_total as usize + raw_left.len(), rows.len());

        // Verify exact bucket breakdown.
        assert!(hourly.iter().any(|h| h.hour_start_ms == old_h1 && h.performer == a && h.route == "kj cas get" && h.allowed && h.read_count == 2));
        assert!(hourly.iter().any(|h| h.hour_start_ms == old_h1 && h.performer == a && h.route == "kj cas get" && !h.allowed && h.read_count == 1));
        assert!(hourly.iter().any(|h| h.hour_start_ms == old_h2 && h.performer == b && h.route == "sftp" && h.allowed && h.read_count == 2));

        // Second compaction with same cutoff is a clean idempotent no-op.
        let again = db.compact_cas_reads(cutoff).unwrap();
        assert_eq!(again.compacted_raw_rows, 0);
        let rolled_after: i64 = db.cas_reads_hourly(None, 100).unwrap().iter().map(|h| h.read_count).sum();
        assert_eq!(rolled_after, 5);
    }

    /// B1: `OwnerUserKey` audit MUST reject worker models carrying a live-person
    /// or `PrincipalId::system()` requester, and root principals without a
    /// positively verified user key.
    #[test]
    fn b1_owner_audit_denies_worker_with_person_or_system_requester_and_unverified_root() {
        let db = KernelDb::temporary().unwrap();
        let owner = make_char(&db, "owner", true);
        let worker = make_char(&db, "worker", false);
        let author = make_char(&db, "author", false);
        let ctx_author = make_ctx(&db, "author-ctx", author, None);

        let h = ContentHash::from_data(b"b1-secret").to_string();
        db.create_artifact(PutArtifactParams {
            artifact_id: None,
            subject: "B1 secret".into(),
            filename: None,
            retention_class: RetentionClass::SessionWork,
            content_hash: h.clone(),
            mime_type: "text/plain".into(),
            size_bytes: 9,
            note: None,
            request_key: None,
            origin: origin(author, Some(ctx_author), ArtifactSourceKind::Put),
        })
        .unwrap();

        // (a) Worker model with live-person requester (even if owner_user_key=true) -> DENIED!
        let worker_with_person_req = ArtifactReader {
            requester: owner,
            performer: worker,
            context: None,
            owner_user_key: true,
        };
        assert!(!db.is_verified_owner_audit(&worker_with_person_req).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&h), &worker_with_person_req, ArtifactOperation::Read).unwrap());

        // (b) Worker model with PrincipalId::system() requester -> DENIED!
        let worker_with_sys_req = ArtifactReader {
            requester: PrincipalId::system(),
            performer: worker,
            context: None,
            owner_user_key: true,
        };
        assert!(!db.is_verified_owner_audit(&worker_with_sys_req).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&h), &worker_with_sys_req, ArtifactOperation::Read).unwrap());

        // (c) Root principal without verified user key -> DENIED!
        let root_no_key = ArtifactReader {
            requester: owner,
            performer: owner,
            context: None,
            owner_user_key: false,
        };
        assert!(!db.is_verified_owner_audit(&root_no_key).unwrap());
        assert!(!authorize(&db, ByteTarget::RawHash(&h), &root_no_key, ArtifactOperation::Read).unwrap());

        // Positive verified OwnerUserKey (performer == requester == live person) -> ALLOWED!
        let verified_owner = ArtifactReader {
            requester: owner,
            performer: owner,
            context: None,
            owner_user_key: true,
        };
        assert!(db.is_verified_owner_audit(&verified_owner).unwrap());
        assert!(authorize(&db, ByteTarget::RawHash(&h), &verified_owner, ArtifactOperation::Read).unwrap());
    }

    /// B2: Merely viewing/joining an ordinary context MUST NOT confer ownership
    /// or `GrantScope::Context` membership when the caller does not perform it.
    /// And `principal:<hex>` / `collection` grants match `performer` only, never `requester`.
    #[test]
    fn b2_joined_viewer_context_and_requester_do_not_confer_ownership_or_grants() {
        let db = KernelDb::temporary().unwrap();
        let alice = make_char(&db, "alice", false);
        let bob = make_char(&db, "bob", false);
        let curator = make_char(&db, "curator", false);
        let owner = make_char(&db, "owner", true);
        let ctx_a = make_ctx(&db, "ctx-a", alice, None);
        let ctx_b = make_ctx(&db, "ctx-b", bob, None);

        let h = ContentHash::from_data(b"joined-viewer-secret").to_string();
        let (art, _) = db
            .create_artifact(PutArtifactParams {
                artifact_id: None,
                subject: "Alice draft".into(),
                filename: None,
                retention_class: RetentionClass::SessionWork,
                content_hash: h.clone(),
                mime_type: "text/plain".into(),
                size_bytes: 20,
                note: None,
                request_key: None,
                origin: origin(alice, Some(ctx_a), ArtifactSourceKind::Put),
            })
            .unwrap();

        // Bob passes `context: Some(ctx_a)` (as if joined/viewing ctx_a) -> DENIED!
        let bob_viewing_a = ArtifactReader {
            requester: bob,
            performer: bob,
            context: Some(ctx_a),
            owner_user_key: false,
        };
        assert!(!authorize(&db, ByteTarget::RawHash(&h), &bob_viewing_a, ArtifactOperation::Read).unwrap());

        // Grant to ctx_b: curator viewing ctx_b MUST NOT inherit ctx_b's grant!
        db.create_artifact_grant(
            &art.artifact_id,
            GrantMode::ThisRevision,
            1,
            GrantScope::Context,
            &ctx_b.to_hex(),
            alice,
        )
        .unwrap();
        let curator_viewing_b = ArtifactReader {
            requester: curator,
            performer: curator,
            context: Some(ctx_b),
            owner_user_key: false,
        };
        assert!(!authorize(&db, ByteTarget::RawHash(&h), &curator_viewing_b, ArtifactOperation::Read).unwrap());

        // Collection grant for `curator`: worker `dave` (no ctx_b grant) with
        // `requester = curator` MUST NOT inherit `curator`'s collection grant!
        let dave = make_char(&db, "dave", false);
        db.grant_collection_access("vault", curator, owner).unwrap();
        db.create_artifact_grant(
            &art.artifact_id,
            GrantMode::ThisRevision,
            1,
            GrantScope::Collection,
            "vault",
            alice,
        )
        .unwrap();
        let worker_with_curator_req = ArtifactReader {
            requester: curator,
            performer: dave,
            context: None,
            owner_user_key: false,
        };
        assert!(!authorize(&db, ByteTarget::RawHash(&h), &worker_with_curator_req, ArtifactOperation::Read).unwrap());
    }

    /// H4: Unicode bytes after `/v/cas/` never panic; cross-chunk `/v/cas` refs,
    /// future clip recipes, and transitive `CLIP_MIME` inner `media` digests are
    /// all preserved by mark-and-sweep GC.
    #[tokio::test]
    async fn h4_gc_handles_unicode_cross_chunk_refs_future_recipes_and_transitive_clips() {
        let kernel = Kernel::new_ephemeral("h4-gc-roots").await;
        let cas = kernel.cas();

        // 1. Unicode text after `/v/cas/` must never panic, and manifest pointers extract cleanly!
        let mut unicode_out = HashSet::new();
        crate::kernel_db::extract_v_cas_hashes("/v/cas/🎉/🚀漢字テスト", &mut unicode_out);
        assert!(unicode_out.is_empty());
        let sample_manifest_hash = ContentHash::from_data(b"manifest-sample").to_string();
        let mut manifest_out = HashSet::new();
        crate::kernel_db::extract_manifest_hashes(
            &format!("snapshot manifest {sample_manifest_hash} done"),
            &mut manifest_out,
        );
        assert!(manifest_out.contains(&sample_manifest_hash));

        // 2. Cross-chunk `/v/cas/<ab>/<hash>` reference split across two chunks.
        let chunk_hash = cas.store(b"split-chunk-spill", "text/plain").unwrap();
        let full_ref = format!("/v/cas/{}/{}", chunk_hash.prefix(), chunk_hash);
        let (part1, part2) = full_ref.split_at(14);

        // 3. Transitive `CLIP_MIME` -> inner `media` blob referenced by a future Recipe!
        let media_hash = cas.store(b"inner-wav-bytes", "audio/wav").unwrap();
        let clip_json = serde_json::json!({
            "v": 1,
            "media": media_hash.to_string(),
            "mime": "audio/wav",
            "label": "kick",
        })
        .to_string();
        let clip_hash = cas.store(clip_json.as_bytes(), kaijutsu_audio::CLIP_MIME).unwrap();
        let orphan_hash = cas.store(b"sweep-me", "text/plain").unwrap();

        let actor = PrincipalId::new();
        {
            let db = kernel.kernel_db().lock();
            let doc_id = ContextId::new();
            let ws_id = db.get_or_create_default_workspace(actor).unwrap();
            db.insert_document(&crate::kernel_db::DocumentRow {
                document_id: doc_id,
                workspace_id: ws_id,
                doc_kind: kaijutsu_types::DocKind::Conversation,
                language: None,
                path: None,
                created_at: 1,
                created_by: actor,
            })
            .unwrap();
            db.conn_for_ledger()
                .execute(
                    "INSERT INTO blocks
                        (document_id, principal_id, seq, order_key, role, kind, status,
                         content_type, task_status, char_len, created_at, updated_at)
                     VALUES (?1, ?2, 1, '0001', 'tool', 'tool_result', 'done',
                             'text/plain', 'none', 50, 1, 1)",
                    rusqlite::params![doc_id.as_bytes().as_slice(), actor.as_bytes().as_slice()],
                )
                .unwrap();
            db.conn_for_ledger()
                .execute(
                    "INSERT INTO block_chunks (document_id, principal_id, seq, chunk_no, body)
                     VALUES (?1, ?2, 1, 0, ?3), (?1, ?2, 1, 1, ?4)",
                    rusqlite::params![
                        doc_id.as_bytes().as_slice(),
                        actor.as_bytes().as_slice(),
                        format!("prefix {part1}"),
                        format!("{part2} suffix"),
                    ],
                )
                .unwrap();
        }

        // Schedule a future deferred clip cell referencing `clip_hash` on a track timeline.
        struct NoopResolver;
        impl kaijutsu_hyoushigi::Resolver for NoopResolver {
            fn id(&self) -> kaijutsu_hyoushigi::ResolverId {
                kaijutsu_hyoushigi::ResolverId::new("cas-commit")
            }
            fn estimate_cost(
                &self,
                _params: &serde_json::Value,
                _rctx: &dyn kaijutsu_hyoushigi::ResolverCtx,
            ) -> std::time::Duration {
                std::time::Duration::from_millis(10)
            }
            fn compute_basis(
                &self,
                _params: &serde_json::Value,
                _rctx: &dyn kaijutsu_hyoushigi::ResolverCtx,
            ) -> kaijutsu_hyoushigi::ContextHash {
                kaijutsu_hyoushigi::ContextHash::of(b"gc-test")
            }
            fn resolve(
                &self,
                _params: &serde_json::Value,
                _rctx: &dyn kaijutsu_hyoushigi::ResolverCtx,
            ) -> kaijutsu_hyoushigi::ResolveFuture {
                Box::pin(async { Ok(kaijutsu_hyoushigi::Resolution::new(b"", "text/plain")) })
            }
        }
        let track = kaijutsu_types::TrackId::new("gc-track").unwrap();
        let tl = kernel.arm_track_timeline(
            track.clone(),
            crate::hyoushigi::BeatPolicy::musician_default().clock(),
            kaijutsu_types::Tick::ZERO,
        );
        {
            let mut guard = tl.lock();
            guard.register_resolver(Box::new(NoopResolver));
            let cell = kaijutsu_hyoushigi::Cell::deferred_on(
                kaijutsu_hyoushigi::Span::new(
                    kaijutsu_hyoushigi::Tick::new(1000),
                    kaijutsu_types::TickDelta::new(400),
                ),
                kaijutsu_hyoushigi::Recipe {
                    resolver: kaijutsu_hyoushigi::ResolverId::new("cas-commit"),
                    params: serde_json::json!({ "hash": clip_hash.as_str(), "mime": kaijutsu_audio::CLIP_MIME }),
                    query: kaijutsu_hyoushigi::ContextQuery::default(),
                    fallback: kaijutsu_hyoushigi::Fallback::Skip,
                },
                track,
                actor,
            );
            guard.schedule(cell).unwrap();
        }

        let report = run_cas_gc(&kernel, false, 0, false).unwrap();
        assert_eq!(report.removed_objects, 1, "{report:?}");
        assert!(!cas.exists(&orphan_hash));
        assert!(cas.exists(&chunk_hash), "cross-chunk /v/cas reference must survive GC");
        assert!(cas.exists(&clip_hash), "future recipe clip hash must survive GC");
        assert!(cas.exists(&media_hash), "transitive CLIP_MIME media blob must survive GC");
    }

    /// M3: `resolve_turn_media` fails closed (omits media blocks) when context lookup
    /// finds no context row rather than synthesizing an arbitrary PrincipalId.
    #[tokio::test]
    async fn m3_resolve_turn_media_fails_closed_on_missing_context() {
        let kernel = Kernel::new_ephemeral("m3-turn-media").await;
        let hash = kernel.cas().store(b"not-for-unknown-ctx", "image/png").unwrap();
        let blocks = crate::block_store::shared_block_store(PrincipalId::system());
        let mut messages = vec![crate::llm::Message {
            role: crate::llm::Role::User,
            content: crate::llm::MessageContent::Blocks(vec![crate::llm::ContentBlock::Media {
                hash: hash.to_string(),
                media_type: "image/png".into(),
                data_base64: None,
            }]),
            turn_scoped: false,
        }];
        let slots = crate::model_resolution::TurnMediaSlots {
            turn_backend: Some("b".into()),
            turn_model: Some("m".into()),
            image: Some(crate::model_resolution::MediaSlotTarget {
                role: "image",
                backend: "b".into(),
                model: "m".into(),
            }),
            audio: None,
            video: None,
        };
        // ContextId::new() has no row in KernelDb -> must omit media block!
        crate::llm::resolve_turn_media(
            &mut messages,
            kernel.cas().clone(),
            None,
            kernel.kernel_db(),
            &blocks,
            &slots,
            ContextId::new(),
        )
        .await;
        let crate::llm::MessageContent::Blocks(parts) = &messages[0].content else {
            panic!("expected blocks");
        };
        assert!(
            matches!(&parts[0], crate::llm::ContentBlock::Text { text } if text.contains("omitted")),
            "missing context must fail closed and omit media: {:?}",
            parts[0]
        );
    }
}
