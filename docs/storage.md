# Storage: what the kernel keeps

Architecture direction (Amy, 2026-12-21): observe every read without storing
read-only file copies, keep hashes where paths are referenced, keep kernel state
centered on the present, and retire the conversation `oplog`.

Steps 1–4 are built; steps 5–10 remain open ([issues.md](issues.md)).

## Current state (Steps 1–4 built)

- **Step 1 — Growth report & read events:** `kj system status --storage` reports
  database sizes and largest tables (`kernel_db/storage_report.rs`).
  `file_read_event.rs` emits telemetry read events (never written to `kernel.db`)
  at all five caller routes: shell `MountBackend`, file tools, editor open,
  disk side of `kj diff`, and SFTP.
- **Step 2 — Clean reads stop minting documents:** `FileDocumentCache::read_text`
  (`file_tools/cache.rs`) serves clean reads without creating a durable `File`
  document.
- **Step 3 — `buffers.db`:** Opened alongside `kernel.db` (`buffers_db.rs`).
  Actual schema holds `file_buffers` (with `text`, `text_len`, `text_hash`,
  `ROW_TEXT_LIMIT = 4 MiB` — no `file_buffer_ops` yet) and
  `file_buffer_divergences`. `dirty_file_buffers` and file documents remain
  authoritative during dual-write/reconciliation.
- **Step 4 — Block rows dual-write:** `blocks`, `block_chunks`, `block_payloads`,
  and `block_row_divergences` live in `kernel_db/schema.rs` alongside
  `documents.rows_written`. Mutations dual-write rows via `apply_block_rows`, and
  boot compares rows against the replayed journal (`reconcile_block_rows`),
  logging and rebuilding mismatches. `load_from_db` still loads from snapshot +
  `oplog`.
- **Index filter:** `kaijutsu-server/src/rpc.rs` filters `block.*` events
  through `index_event_of` before feeding `spawn_index_watcher`.

## Target design (Steps 5–10)

5. **Load from block rows:** Switch `load_from_db` to read `blocks` /
   `block_chunks` / `block_payloads` (`ORDER BY order_key, principal_id, seq`),
   keeping the journal briefly as rollback.
6. **Streaming text by read (`readText`), not push:** Append streamed deltas to
   in-memory `String` and flush asynchronously to `block_chunks` without bumping
   document `version`. Clients poll `readText(context, [(block, gen, have)], waitMs)`
   using opaque `gen` + Unicode scalar offsets (`have`, `len`), receiving
   `rate`, `lastDeltaAgeMs`, and `nextPollMs`. Structural events stay on the
   change feed; `textAppended` leaves the wire. Stated exception to "commit, then
   publish", limited to the tail of a streaming block.
7. **Single-transaction fork and rotation:** Copy unchanged block rows with
   `INSERT ... SELECT` inside the child's document/context transaction.
8. **Metadata-only boot:** Read `documents` at boot; lazy-load blocks on first
   touch; scan open blocks via `idx_blocks_open`. Audit callers treating
   "in store" as "exists".
9. **Retire conversation journal:** Remove `oplog`, `doc_snapshots`, compaction,
   and replay. Keep `kernel.db` transactional for blocks + companion rows
   (approvals, drifts, deliveries, watches, shadow renditions).
10. **Clean orphan file documents and vacuum:** On a stopped kernel with a
    sealed backup, drop legacy unreferenced file documents and vacuum.

## Remaining open items & questions

Tracked in [issues.md](issues.md): `file_buffer_ops` vs. whole-text rewrite,
`context_watches` content hash, bounded visible activity index, `readText`
backoff tuning, bulk-walk hashing, telemetry spooling, `cas_reads` retention,
and single-predicate hydration preview.
