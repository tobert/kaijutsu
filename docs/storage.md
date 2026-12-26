# Storage: what the kernel keeps

A proposal, not yet built. It covers file buffers, conversation blocks and
the journal table `oplog`. Section "Today" is verified against the code at
`d73388a70`; line numbers are from that commit. The proposal merges two
independent designs; "Two designs" says where they differed. Open questions
are at the end.

## Direction

Amy, 2026-12-21:

- The kernel observes every read. It does not keep a copy of a file that was
  only read.
- Where the kernel refers to a file by path, it keeps a hash of the content.
- Kernel state tracks the present, plus at most a short buffer. The past is
  reconstructed from the data systems that telemetry feeds.
- The journal becomes a small, ephemeral structure.

## Today

Paths are under `crates/kaijutsu-kernel/src/` unless a crate is named.

**One storage form for every document.** Conversations, board topics and
files are all documents. A document's durable form is one encoded
whole-document blob in `doc_snapshots` plus delta rows in `oplog`
(`kernel_db/schema.rs:346`). There is no table of blocks.

**Writing.** Each accepted mutation calls `journal_op` (`block_store.rs:1185`).
One transaction appends the op row, runs the caller's `record` closure (drift
deliveries and similar rows) and stamps context activity. At 500 ops or 1 MiB
(`block_store.rs:150`) `compact_locked` encodes the whole document, replaces
the snapshot, deletes the ops below it and runs a truncating WAL checkpoint.

**Reading.** `load_from_db` (`block_store.rs:3345`) hydrates every document at
boot; `load_one_from_db` (`:3540`) does one lazily. Both decode the snapshot
and replay the ops after it. Nothing else reads the journal except
`block_content_at_seq` (`:3675`), whose one caller is `kj diff --from/--to`
(`kj/diff.rs:256`). The change feed, fork, rotation and client reads use the
in-memory document.

**Version.** A document's `version` counts its mutations. Load rebuilds it as
the snapshot's version plus the number of replayed ops (`block_store.rs:3511`,
`:3625`). The change feed, client de-duplication, the fork and rotation
checks (`kj/fork.rs`, `kj/rotate.rs`, `expected_version`) and tool
acknowledgements depend on it never rewinding. Journal sequence numbers are a
different counter and never leave the kernel.

**Streaming.** Each streamed text delta (`runtime/llm_stream.rs:2683`) calls
`append_text_as` (`block_store.rs:3052`) and so commits its own transaction.
Nothing batches.

**Files.** A read on a writable mount goes through the buffer cache
(`runtime/mount_backend.rs:465`). On a miss the cache creates a File document
(`file_tools/cache.rs:405`): a `documents` row and a first op holding the
whole text, with `path` set to `None` (`block_store.rs:753`). The document id
is a UUIDv5 of the path (`file_tools/cache.rs:1108`). The in-memory cache
keeps 64 entries; the stored document is never removed.

An edited, unsaved file survives a restart only through that document.
`dirty_file_buffers` (`kernel_db/schema.rs:1287`) holds a marker: path,
context, loaded generation, time. It holds no text. The cache fails loudly
when the marker exists and the document has no content
(`file_tools/cache.rs:445`).

**History.** `block_content_at_seq` refuses a sequence at or below the
snapshot (`block_store.rs:3699`). History therefore reaches back only to the
last compaction. A file document has one op and is rarely compacted, so its
history is complete by accident.

**Events.** The semantic index subscribes to block events with no filter on
document kind (`kaijutsu-server/src/rpc.rs:944`), so file text is indexed.
The vi reconciler follows text events for open files; it needs the events,
not the stored rows.

### What it cost

Measured on a stopped copy of the live database on 2026-12-21:

| | Size | Rows |
|---|---|---|
| `oplog` | 4.1 GB | 288,477 |
| `doc_snapshots` | 1.2 GB | 1,876 |
| whole file | 5.67 GB | |

148,410 of 150,088 documents are files, each with one op. One recursive
`grep` over a directory of worktrees created 90,483 of them in three minutes.
Conversation ops are 144 MB. A conversation snapshot averages 648 KB and the
largest is 32 MB; each compaction rewrites it whole.

## Contributing factors

1. A read creates durable state. The comment above the read path says a read
   should not mint a document; the code applies that to read-only mounts only.
2. A file document has no owner and no end. Nothing references it, expires it
   or collects it.
3. The row does not record its path, so it cannot be attributed, compared
   with disk or cleaned by location.
4. No bound on one row. Two files of about 100 MB became single ops.
5. The database copies what disk owns.
6. One storage form serves two unlike jobs: a conversation that grows by
   small mutations, and a buffer over a file someone else owns.
7. Durability is per delta and compaction is per document, so write volume
   follows conversation size, not change size.
8. Nothing reports database growth.
9. A bulk read also floods block events: that minute the index subscription
   overflowed and rescanned every context.

## Proposal

### 1. File buffers hold no documents

- A clean file is not kernel state. A read is a VFS read plus one read
  event. A small in-memory cache of clean text is allowed; nothing may
  depend on it.
- A buffer exists for a file that is dirty or open in vi. Its text is in
  memory; an unsaved edit is durable in `file_buffers`.
- vi sessions, `kj diff` and `kj swap` read buffers. The reconciler keeps
  receiving text events for open buffers, published from the buffer layer.
- File text leaves the semantic index. Search over files, if wanted, is a
  feature to design against read events and disk, not a side effect.

```sql
CREATE TABLE file_buffers (
    path            TEXT    NOT NULL PRIMARY KEY,
    buffer_id       BLOB    NOT NULL,
    base_hash       TEXT    NOT NULL,
    base_generation INTEGER,
    base_text       TEXT    NOT NULL,
    owner           BLOB    NOT NULL,
    context_id      BLOB,
    dirtied_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    next_rev        INTEGER NOT NULL DEFAULT 0 CHECK (next_rev >= 0),
    acked_at        INTEGER
);

CREATE TABLE file_buffer_ops (
    path         TEXT    NOT NULL REFERENCES file_buffers(path) ON DELETE CASCADE,
    rev          INTEGER NOT NULL CHECK (rev >= 0),
    pos          INTEGER NOT NULL CHECK (pos >= 0),
    insert_text  TEXT    NOT NULL DEFAULT '',
    delete_chars INTEGER NOT NULL DEFAULT 0 CHECK (delete_chars >= 0),
    at           INTEGER NOT NULL,
    PRIMARY KEY (path, rev)
) WITHOUT ROWID;
```

- The first edit writes the row with `base_text` taken from disk, and its
  hash. Each later edit appends one small op. At 64 ops or 256 KiB the ops
  fold into `base_text` in one transaction.
- Recovery reads `base_text`, replays the ops and compares the result with
  disk. Equal means the save landed before the row was removed: delete the
  row. Different means an unacknowledged swap, handled as `kj swap` does now.
- A save writes the file, then deletes the row. A crash between the two is
  the "equal" case above.
- A save without `!` refuses when disk's hash or generation no longer
  matches the base.
- This is the one journal that remains. It belongs to one unsaved buffer
  and ends at save or discard. `kj diff --from/--to` addresses its `rev`
  values, so the feature keeps working and now survives a restart.

A simpler first cut is allowed: no op table, `base_text` rewritten on each
edit. It costs one file-sized write per edit and loses `kj diff --from`.

**The read event.** Emitted where a caller's read enters the kernel: the
shell's `MountBackend::read`, the file tools, editor open, the disk side of
`kj diff`, SFTP. Not inside the mount table, so the kernel's own reads of rc
and config are not counted. Fields: performer, requester, context, path,
size, content hash, range, route, generation. It is emitted after the bytes
are read and before they are returned.

It goes to telemetry, never to `kernel.db`. A sink failure must not fail the
read; it increments a dropped-event counter and logs.

A ranged read hashes the bytes served and records the range. Whether a bulk
walk hashes every file is an open question below.

**Other places that name a file.** `context_watches` gains the hash at the
last delivered change. A `BlockKind::File` block in a conversation holds a
reference and a hash, not a body.

### 2. Blocks are rows

`documents` stays as the registry and gains the version:

```sql
ALTER TABLE documents ADD COLUMN version INTEGER NOT NULL DEFAULT 0;

CREATE TABLE blocks (
    document_id   BLOB    NOT NULL REFERENCES documents(document_id) ON DELETE CASCADE,
    principal_id  BLOB    NOT NULL,
    seq           INTEGER NOT NULL CHECK (seq >= 0),
    order_key     TEXT    NOT NULL,
    tick          INTEGER NOT NULL,
    parent_principal    BLOB,
    parent_seq          INTEGER,
    tool_call_principal BLOB,
    tool_call_seq       INTEGER,
    role          TEXT    NOT NULL,
    kind          TEXT    NOT NULL,
    status        TEXT    NOT NULL,
    content_type  TEXT    NOT NULL,
    task_status   TEXT    NOT NULL,
    collapsed     INTEGER NOT NULL DEFAULT 0 CHECK (collapsed IN (0,1)),
    ephemeral     INTEGER NOT NULL DEFAULT 0 CHECK (ephemeral IN (0,1)),
    excluded      INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0,1)),
    turn_scoped   INTEGER NOT NULL DEFAULT 0 CHECK (turn_scoped IN (0,1)),
    is_error      INTEGER NOT NULL DEFAULT 0 CHECK (is_error IN (0,1)),
    exit_code     INTEGER,
    tool_kind     TEXT,
    tool_name     TEXT,
    tool_use_id   TEXT,
    source_context BLOB,
    source_model  TEXT,
    drift_kind    TEXT,
    file_path     TEXT,
    char_len      INTEGER NOT NULL DEFAULT 0 CHECK (char_len >= 0),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    deleted_at    INTEGER,
    PRIMARY KEY (document_id, principal_id, seq)
) WITHOUT ROWID;
CREATE INDEX idx_blocks_order ON blocks(document_id, order_key, principal_id, seq)
    WHERE deleted_at IS NULL;
CREATE INDEX idx_blocks_open ON blocks(status, document_id)
    WHERE deleted_at IS NULL AND status IN ('running', 'waiting');

CREATE TABLE block_chunks (
    document_id  BLOB    NOT NULL,
    principal_id BLOB    NOT NULL,
    seq          INTEGER NOT NULL,
    chunk_no     INTEGER NOT NULL CHECK (chunk_no >= 0),
    body         TEXT    NOT NULL,
    PRIMARY KEY (document_id, principal_id, seq, chunk_no),
    FOREIGN KEY (document_id, principal_id, seq)
        REFERENCES blocks(document_id, principal_id, seq) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE TABLE block_payloads (
    document_id  BLOB    NOT NULL,
    principal_id BLOB    NOT NULL,
    seq          INTEGER NOT NULL,
    tool_input   TEXT,
    stderr       TEXT,
    signature    TEXT,
    output       TEXT,
    error        TEXT,
    notification TEXT,
    PRIMARY KEY (document_id, principal_id, seq),
    FOREIGN KEY (document_id, principal_id, seq)
        REFERENCES blocks(document_id, principal_id, seq) ON DELETE CASCADE
) WITHOUT ROWID;
```

The column list follows `BlockHeader` and `BlockSnapshot`
(`kaijutsu-types/src/block.rs`) and is checked against them when built.

- **Three tables by access pattern.** Headers and order in `blocks`, text in
  `block_chunks`, large kind-specific fields in `block_payloads`. Listing,
  ordering and status queries never touch text.
- **Enumerated columns carry no `CHECK`.** SQLite cannot alter one; the
  parse in Rust closes the set, as `backends.kind` already does
  (`kernel_db/schema.rs:890`).
- **Identity.** The primary key is the block id. A deleted block keeps its
  row with `deleted_at` set and loses its chunks and payload, so an id is
  never reused. A principal's next id is `MAX(seq) + 1` over live and
  deleted rows.
- **Order.** `ORDER BY order_key, principal_id, seq` over live rows, the
  sort `block_ids_ordered` does now (`blocks/block_store.rs:139`). Equal
  order keys are legal; the id breaks the tie.
- **Version.** Every mutation's transaction runs
  `UPDATE documents SET version = version + 1 ... RETURNING version`, and
  the in-memory version is set from the result before any event is
  published. Load reads the column.
- **One transaction.** The block rows, the version, and the operation's
  companion rows (`block_provenance`, `drift_deliveries`, approval
  redemption, `execution_notifications`, watch delivery, shadow renditions,
  the throttled activity stamp) commit together, as `journal_op` arranges
  today.
- **The in-memory document remains the mutation engine.** A mutation still
  produces a `SyncPayload`; it becomes the write plan for rows, not a stored
  blob. Snapshots, compaction, replay and the truncating checkpoint are
  deleted.
- **Fork and rotation** copy rows with `INSERT ... SELECT` where a block is
  unchanged, in one transaction with the child's document and context rows.
  Today those are two transactions.
- **Boot** reads `documents` only. A document's blocks load when it is first
  touched. The restart sweep finds open blocks through `idx_blocks_open`.
  Callers that treat "in the store" as "exists" have to be split into
  "exists" and "is loaded".

### 3. Streaming text is read, not pushed

Amy, 2026-12-21: inference writes to storage asynchronously and clients
read back at a rate they choose. Text needs no notification.

**Kernel side.** A streamed delta appends to the block's `String` in memory
and returns. A background flusher appends pending text to `block_chunks` on
its own schedule and at the block's terminal status. A delta does not bump
the document version and commits nothing by itself.

**Client side.** A client holds, for each block it shows, the number of
characters it has. It asks:

```
readText(context, [(block, gen, have)], waitMs) ->
    [(block, gen, text from `have`, len, status, rate, lastDeltaAgeMs)], nextPollMs
```

- `gen` is an opaque text generation for the block. It changes whenever the
  text is replaced, and whenever an in-memory tail was lost, as after a
  kill. An offset alone cannot tell a replacement of the same or greater
  length from growth, so the cursor is the pair.
- `text` is everything past `have` when `gen` matches. When it does not,
  the block comes back whole under its new `gen`. A client drops a reply
  whose `gen` is older than the one it holds.
- `have` and `len` count Unicode scalar values, the unit `TextEdit` uses.
  Every client counts the same way; emoji and combining marks are in the
  tests.
- `rate` is the kernel's running estimate of characters per second for that
  block, and `lastDeltaAgeMs` how long since it last grew. These are the
  residual the client tunes against.
- `nextPollMs` is the kernel's suggestion, derived from the same numbers:
  short while text is arriving, long when the context is idle. The client
  may poll sooner for its own reasons, such as active input.
- `waitMs`, when not zero, lets the call wait until any listed block grows
  or changes. A client that prefers one outstanding call to a timer uses
  that; the reply is the same.

**What the change feed still carries.** Structural events only: a block
inserted, a status change, exclusion, a move, a replaced text. They are
low-rate, each commits in a transaction and bumps the version. A new
`running` block is the cue for an idle client to start reading quickly, so
a backed-off poll does not delay the first paint of a new turn. A
terminal status is the cue to read once more, so the final suffix is not
left behind by a client that was waiting. On reconnect a client reads every
block that is still running; it does not wait for an event.
`textAppended` leaves the wire.

**Consequences.**

- Version is durable by construction: only transactional changes move it.
- A burst of text cannot overflow a subscription. There is nothing queued
  per delta.
- A client can see text that has not reached disk. After a kill a block may
  come back shorter than a client held; the restart has cancelled that turn,
  and the new `gen` tells the client to take the shorter text. This is
  a stated exception to "commit, then publish", limited to the tail of a
  streaming block.
- vi buffers can be read the same way.

**The alternative not taken:** commit each batch, then publish its text on
the feed at the committed version. It keeps push delivery and costs a
visibility delay, an ordering rule between flush and publish, and a version
bump per batch.

Measure before and after, under concurrent turns: p95 time to first paint,
p95 gap between paints, and reads per second per client.

### 4. What is left of the journal

For conversations, nothing: no `oplog`, no `doc_snapshots`. SQLite's own
log is the crash recovery. A client that misses events asks the kernel
again, which is already the rule.

For files, `file_buffer_ops`, as above.

If durable undo of conversation edits is ever wanted, it is its own
feature with its own bound.

### 5. Database files

- **`kernel.db`**: documents, blocks, chunks, payloads and every table a
  mutation commits with. These cannot be split: SQLite in WAL mode commits
  each attached file separately, so a crash could leave an approval redeemed
  without its block.
- **`buffers.db`**: `file_buffers`, `file_buffer_ops` and the editor
  recovery tables. No conversation invariant commits with an unsaved edit;
  `mark_dirty` already commits the marker apart from the text
  (`file_tools/cache.rs:600`). Edit churn then stays out of the main file,
  its log and its backups. The only cross-file sequence is a save, ordered
  so that text is never lost.
- **Telemetry** leaves `kernel.db`. `cas_reads` stays for now: it is an
  admission record that fails the read when it cannot be written. Its
  growth needs a retention decision.

### 6. Growth is visible

`kj system status` reports each database's size and its largest tables. A
jump between two reports is logged at warn.

## What changes for contexts and blocks

- A context row is unchanged. `documents` shrinks to conversations and
  board topics.
- A block's meaning is unchanged: same id, parent, role, kind, status, text
  as a `String` in memory, same events on the wire. Chunking is an at-rest
  encoding.
- One sequencer still orders every mutation.
- Streamed text is read by offset. The feed carries structure, not text.

## Build order

Each step ships and is verified alone.

1. **Growth report and read event**, with no storage change. The report is
   the baseline every later step is measured against. Measure event volume
   for a week.
2. **Reads stop minting documents.** Split the cache's read from
   open-for-edit. Test: a recursive `grep` over a fixture tree leaves
   `documents` unchanged and emits one event per file.
3. **`buffers.db`.** Dirty text moves there; existing dirty buffers are
   migrated; `kj swap` and `kj diff` read it. Test with a child process
   killed at each point of an edit and a save.
4. **Block tables and `documents.version`, written alongside the journal.**
   A check at load compares rows with the replayed document, including
   order, and fails loudly on a difference. Run on the live kernel for some days.
5. **Load from rows.** The journal is still written, as the rollback.
6. **Text by read.** Add `readText`; clients move to it; the flusher
   replaces the per-delta transaction; `textAppended` leaves the wire.
7. **Fork and rotation in one transaction.**
8. **Boot reads metadata only.** Apart from step 7, so a regression in
   either is attributable.
9. **Remove journal, snapshots, compaction and replay.** About 1,000 lines
   of production code and 2,000 of tests, by an unverified estimate.
10. **Delete file documents and vacuum**, on a stopped kernel with a sealed
    backup. Their paths are not recorded, so this is a delete, not an
    archive.

Migration for step 4 runs the existing loader as the decoder. It already
repairs old documents that lack order keys and ticks; a second decoder would
reorder them. It converts one document per transaction and can resume.
Rehearse on a copy of the production database and record load time and size
before and after.

## Two designs

One design is the lead's. The other came from kaibo's `deepseek` cast, which
read the code without seeing the first. They agreed on: no document for a
read, an event to telemetry, blocks as rows with tombstones, a version
column bumped in every transaction, no conversation journal, and conversation
tables staying in one file.

Where they differed, and what this note took:

| Question | Lead | Second | Taken |
|---|---|---|---|
| Block text | one column, rewritten at each flush | append-only chunks | chunks |
| Streaming and version | publish each delta, flush on a timer, version may trail | commit, then publish | neither: clients read text by offset (Amy) |
| Fields only some kinds use | one encoded `detail` column | columns and a payload table | columns |
| Dirty text | a column on `dirty_file_buffers` | base text plus a bounded op log | op log, with the simple form as a first cut |
| A second database file | none | `buffers.db` | `buffers.db` |
| Cutover | write both forms and compare for some days | switch writers, restore a backup to go back | write both |
| Boot | not addressed | metadata only, load on touch | metadata only |
| Fork | copy rows | one transaction with the context row | one transaction |

The second design's citations were spot-checked, not all re-read.

## Risks

- **Migration fidelity.** A wrong conversion reorders blocks or reuses an
  id. Test with a corpus in the old format: blocks with no order key, two
  with equal keys, a tombstone holding a principal's highest seq, several
  principals with gaps, a draft, every optional field set. The dual-write
  comparison in step 4 is the guard on real data.
- **Text read by offset.** A client must never show text twice or keep text
  the kernel no longer has. Test with a randomised producer against the
  real client, a replacement mid-stream of the same and of greater length,
  a stale reply arriving after a newer one, and a kill that leaves the
  block shorter than the client's offset.
- **Idle wake.** A backed-off client must still paint a new turn promptly.
  Test that a structural event resets the poll.
- **Dirty buffers across a crash.** `buffers.db` is the only copy of an
  unsaved edit. Kill at each point; assert the text, the refusal when disk
  moved, and no phantom swap after a save.
- **"In the store" no longer means "exists."** Lazy boot changes what
  `contains` means for every caller.
- **Telemetry becomes the history.** A dropped event is lost history.

## Open questions

1. Poll timing: how the kernel derives `nextPollMs`, and how far an idle
   client backs off.
2. Read events: hash every file a bulk walk reads, or record size and
   generation and hash on first use?
3. Telemetry delivery: best effort, or a local spool that survives a
   collector outage?
4. Dirty buffers: op log from the start, or the simple form first?
5. Does anyone rely on file text appearing in semantic search?
6. `cas_reads` retention.

- **A bounded read of recent visible activity.** A context reading its own
  last N tool events (kind and status only) is one query if the filter sits
  in a partial index on `blocks (document_id, order_key DESC)` over live,
  included, non-ephemeral, non-draft tool rows: the scan never visits a
  hidden row, so hidden rows cannot shift the window or shape its timing.
  That index does not exist. A call and its result are independent rows,
  even at the window's edge. The reply carries no total, no "more" flag and
  no document version, since a raw version would reveal hidden edits.
- **Visibility that is not a block column.** Private, held and dismissed
  live in the approval, drift and ask state. A bounded reader needs them
  either as a flag on the row, written in the transaction that changes the
  state, or as a join with a refill loop, and the refill loop is where
  hidden rows start to cost time.
- **Inherited rows are not marked.** A fork's copied blocks look like its
  own; only the context row says where it forked from. Excluding inherited
  rows needs the parent's block count at fork time or a column.
- **One hydration predicate.** A plan-only preview of what a model would be
  sent, with a reason for each omission, should run the same function over
  block headers that hydration runs. Reasons are computed only for rows the
  caller may see.
