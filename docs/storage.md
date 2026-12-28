# Storage: what the kernel keeps

Architecture direction (Amy, 2026-12-21): observe every read without storing
read-only file copies, keep hashes where paths are referenced, keep kernel state
centered on the present, and retire the conversation `oplog`.

Steps 1–10 are built (Wave 1E retired the conversation `oplog` and
`doc_snapshots`); remaining follow-ups live in [issues.md](issues.md).

## Current state (Steps 1–10 built)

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
- **Step 4 — Block rows:** `blocks`, `block_chunks`, `block_payloads`,
  and `block_row_divergences` live in `kernel_db/schema.rs` alongside
  `documents.rows_written`. Mutations write rows via `apply_block_rows`.
- **Step 5 — Load from block rows:** `load_from_db` and `load_one_from_db` read
  directly from `blocks` / `block_chunks` / `block_payloads`
  (`ORDER BY order_key, principal_id, seq`), preserving exact `order_key` and
  `tick`. Orphan `block_payloads` rows are reported as `Unreadable`, and SQL
  schema/query failures return `ReadRowsError::Db` to stop boot loudly.
- **Step 6 — Streaming text by read (`readText @66`, wire v7):** Streamed deltas
  append directly to the in-memory `String` for running `Role::Model` blocks,
  flush asynchronously (~50 ms coalesced) to `block_chunks` without bumping
  `documents.version`, and stay off the wire (`textAppended` retired via
  `ContextEvent.retired4` / `BlockFlowKind.retired11`). Clients poll
  `readText(context, [(block, gen, have)], waitMs)` (`waitMs <= 5000`,
  `requests <= 128`) using opaque `gen` + Unicode scalar offsets (`have`,
  `len`), receiving `rate`, `lastDeltaAgeMs`, and `nextPollMs` via shared
  `kaijutsu_client::context_feed::TextPollState` (wired in `kaijutsu-tui` and
  `kaijutsu-acp`). Internal `BlockFlow::TextAppended` remains for
  `editor-reconciler`.
- **Step 7 — Single-transaction fork and rollback:** Unfiltered forks copy
  block rows with SQL `INSERT ... SELECT` (`copy_block_rows_for_fork`) inside
  the child transaction while flushing/holding the source guard and clearing
  dangling/cross-context edges. Failed commits roll back a single context from
  committed block rows without poisoning (`restore_entry_on_failure`), bumping
  stream generations so readers cannot splice stale tails.
- **Step 8 — Metadata-only boot:** Server boots via `load_metadata_from_db()`,
  hydrates lazily via `ensure_loaded()`, and scans open blocks via
  `idx_blocks_open` (`documents_with_open_blocks`). Enumerators use
  `known_ids` / `known_ids_by_kind`.
- **Step 9 — Retired conversation journal:** `oplog` and `doc_snapshots` are
  removed from fresh `SCHEMA` (abandoned, not dropped, so existing databases
  preserve rollback rows). Compaction, replay, backfill, and
  `reconcile_block_rows` are gone; `DocKind::File` persists on block rows;
  `kj diff --from`/`--to` fail loudly with a retired-oplog error. A loud boot
  gate refuses `rows_written = 0` documents that still carry legacy `oplog` or
  `doc_snapshots` rows.
- **Step 10 — Offline orphan cleanup & `VACUUM`:** On a stopped server
  (`KernelLock`), `kaijutsu-server cleanup-storage` (`kernel_db/storage_cleanup.rs`)
  lists orphan unreferenced `File` documents (`--dry-run` strictly read-only),
  requires or creates (`--create-backup` via `VACUUM INTO`) a verified sealed
  backup matching `documents` + `PRAGMA user_version` + `integrity_check == 'ok'`,
  deletes unreferenced `File` docs in one transaction, and runs `VACUUM`.
- **Index filter:** `kaijutsu-server/src/rpc.rs` filters `block.*` events
  through `index_event_of` before feeding `spawn_index_watcher`.

## Remaining open items & questions

Tracked in [issues.md](issues.md): `file_buffer_ops` vs. whole-text rewrite,
`context_watches` content hash, bounded visible activity index, `readText`
backoff tuning, bulk-walk hashing, telemetry spooling, `cas_reads` retention,
and single-predicate hydration preview.
