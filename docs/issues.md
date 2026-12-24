# Open Issues

Live work items distilled from prior design and TODO docs, plus architectural observations from code reviews. Code is truth; this exists to track what's *not* in the code yet.

Organized by area. Keep entries terse — link to file:line when a pointer makes the work concrete. When an item ships, delete the entry — if the "how we got here" is worth keeping, move the narrative to [`devlog.md`](devlog.md). See `AGENTS.md`, "Writing, memory, and git".

---

## Release blockers

- **The deploy tools stop on the first upgrade across input authority.** `contrib/deploy_check.py after` and `contrib/deploy-macos.py` probe with `kjc` after the new server starts, and every key is still role `unknown`, so the probe fails with `context not found` and the hold stays. The operator sets roles by hand ([operating.md](operating.md#agent-key-enrollment)). Have `prepare` and the macOS preview report when the running kernel has no key roles, and name the step.
- **A held drift dismissed with no ask row is private only while its context is a console.** `is_held_private` (`runtime/console_assist.rs`) lets the drift's ask decide first; `reconcile_root_held_drifts` and a failed `open_drift_ask` (`kj/drift.rs`) dismiss without recording an ask, so after a rotation or `--no-console` such a body reads as ordinary. It needs a marker that tells an ask-less dismissal from a released drift a person later excluded.
- **`kj wait <console>` cursors run over the redacted log.** A held drift released after a newer visible block sits before the returned cursor, so a `--since` pager does not see it, and a held drift no longer anchors turn detection (`kj/wait.rs`). `approval_drift_blocks` has no index on `block_id`, and each excluded drift costs one lookup per snapshot read.
- **`session attach` returns another agent's live binding.** With an existing live binding the handler returns it without asking whose it is (`kj/session.rs`, the early return before the create path), so an enrolled agent that knows another agent's session id reads that seat's context id, label, parent and senpai. The wire grammar admits the argv. Refuse there unless `binding_is_own`, with a test.
- **A resumed approval carries no key.** `runtime/approval_resume.rs` runs the held command with a synthetic session and `performer: ask.actor`. A person's own held command that contains a house or senpai verb is no longer admitted from the context's binding, since the caller neither performs the context nor presents a `user` key. Untested. Decide whether a resumed run re-reads `auth.db`, as an enrolled create does.
- **The session mirror's subagent attach is refused from a `claude` session seat.** That seat's binding has no house verbs (`assets/defaults/rc/claude/create/S10-binding.kai`), so `kj session attach --subagent` fails the verb gate. No test covers it; the end-to-end test uses the `mcp` character.
- **Worker verbs are not gated by caller in the kernel.** `block`, `drift`, `context list` and the like run on a context the caller only names. For an enrolled key the wire gate alone enforces "everything else refused".
- **A held create's enrollment is checked by agent, not by key.** An approved create resumes after its asker's connection is gone, so the kernel asks `auth.db` whether any key bound to that agent is enrolled to that person (`AuthDb::agent_enrolled_to`), not whether the asking key still is. With two enrolled keys on one agent and person, revoking one does not stop a create the other's ask left held. Record the asking key's fingerprint on the ask to make it exact. `session list` and `session show` narrow to an agent's own bindings only for an enrolled key in the person's console; an agent in its own seat still reads every binding.

- **`interrupted_shell_keeps_observations_through_the_typed_client` fails on `main`.** It passes on `ff6b05c6e` and fails every run from `98d1cc822`: the notice for a command interrupted by a restart no longer contains its observed stdout (`shell_interruption_wire.rs`). `98d1cc822` made some completion notices leave out source and output. Decide whether a recovered command is meant to be one of them, then fix the notice or the test.

## Peer roster and audio nodes

- **A roster nick belongs to one principal.** `kaijutsu-app`, `kaijutsu-tui` and
  `mcp/<label>` are shared nicks, so a second player's attach under one is
  refused (the client logs and goes on without roster presence). Derive the
  nick from the principal, or key presence by principal plus instance, before
  two players share a kernel. The registry key has the same first-come
  shape: an instance-less peer's key is its nick, so another principal that
  first attaches with that string as its instance token holds the key, and
  the instance-less attach is refused. Presence only; nothing is invoked
  through the roster.
- **Retiring a character leaves its live peers and audio nodes attached.**
  `kj character retire` does not detach the roster entries or the audio node a
  retired character's connection still holds; the node stops answering `kj
  audio` only because the send re-checks the live character. Detach them on
  retire. The kernel attach also does not re-check the character after the
  RPC's identity check, so a retire racing an attach can still register a
  node that will not answer.
- **audiod's re-attach on reconnect fails quietly.** The startup attach is
  loud, but `connect_handshake` logs and goes on when a re-attach is refused
  (a retired character, a kernel that refuses the node), so the daemon sits
  `Connected` while the kernel holds no node for it. A refused re-attach
  should stop the daemon.
- **An editor subscription can end without the client knowing.** The editor
  bridge stops after a failure streak (three failed callbacks within 15 s)
  without cancelling the connection, unlike the fell-behind branch; the
  client keeps its connection and never resubscribes. A newer kernel sending
  a register shape an older client cannot decode would end its editor feed
  this way. Cancel the connection as the fell-behind branch does.
- **Two tests fail under a parallel build and pass alone.**
  `turn_holds_ask_wire::a_hold_outlasts_the_tool_call_timeout` (server `it`,
  a 20 s deadline) and `council::gate_e2e::a_council_miss_asks_and_records_its_cause`
  (kernel lib) each failed once while another workspace build or suite ran
  on zorak, then passed alone (13/13, 3/3). Find what each waits on and
  bound it by the work, not the wall clock.
- **A missing mandatory subscription retries forever.** The client joins the
  mandatory subscriptions (`subscribeEditor`, `subscribeTurnEvents`, ...) and
  treats any failure, `Unimplemented` included, as transient. A kernel of the
  same `WIRE_VERSION` that lacks one loops Connecting/Cooldown with a warning
  instead of settling `Terminal` with a version diagnosis.
- **`contrib/install-audiod.py` cannot create its character on a seeded tree.**
  It prints `kj character create audio/<host>`, but `rc_dir` defaults to the
  name and no `audio/<host>` rc directory exists, so the create fails. Give
  audio characters an rc directory (or let the installer name one).
- **Keep media in its original format; resample just in time.** Amy,
  2026-12-19: carry the highest-quality original all the way into CAS, and
  let each consumer resample at the moment it needs to (beat tracking wants
  16-bit mono, others 44.1 or 48 kHz). No house format and no per-node
  copies. Playback already works this way: audiod opens devices at their
  native rate and rodio resamples each cue at the sink. Open: a shared
  kernel helper (symphonia decode, rubato resample) so consumers stop
  each carrying their own, and a measure of its cost on the workers.
- **`executeKj` skips the facade, and the REPL skips part of the shell path.**
  `executeKj` skips the facade check `shellExecute` applies; decide whether it
  should meet it. The REPL meets the shell's `PreCall` hooks
  (`docs/operating.md`, "Input authority"), but not `PostCall` hooks or the
  facade check, and it writes no shell-operation receipt. Its reply has no
  refusal arm, so an ask fails the call and its approval runs the statement in
  the context's shell rather than the REPL. Decide whether `replExec` should
  carry a refusal like `shellSubmit` and run through
  `command::run_without_blocks`.
- **A REPL's `kj` keeps the session that opened it.** `build_session` fixes the
  REPL's `ShellIdentity.session` to the opening connection, and `kj` checks
  that session for the person's own hands (`session_acts_as_owner`). After
  the person reconnects and reattaches, `replExec` passes the `user` key gate
  but `kj ledger allow` in the REPL sees a closed session and refuses
  (inferred from the code, not reproduced). Decide whether a REPL takes the
  attaching connection's session.
- **Why a mismatched period wedges the bluebox is not established.** A 240/9600
  capture beside 241/482 playback wedged it (2026-12-19); 241/9640 beside the
  same playback ran clean for 60 s, so capture now matches playback's period and
  keeps a 40-period buffer. Only that one geometry is proven, on one device. The
  duplex output test is gated behind `KAIJUTSU_TEST_PCM_WITH_OUTPUT=1`; run it
  only with Amy at the card. Playback's device index is assumed equal to
  capture's.
- **The start-up transient's cause is inferred.** Observed: +20,900 ppm for
  0-300 ms after every start, including after an xrun prepare/start (the warm-up
  skips about 560 ms and 27,000 frames each time). Inferred: the bluebox flushes
  about 6.8 ms of pre-buffered audio. Check other capture devices, and whether a
  different period or buffer changes the transient, before shortening the
  warm-up.
- **The USB capture residual is uncompensated.** The driver reports no transfer
  delay on the bluebox, so capture times carry about 1-2 ms of constant error
  (inferred), which shifts alignment against MIDI in a snapshot by that much. By
  decision (Astra Q5) nothing compensates for it; measure it with a loopback
  before anyone does.
- **Duplex capture waits for the system output.** While the `system` output is
  not open, every playback-capable input stays closed, and stays closed if it
  never opens. Pin a device output for a duplex card that should capture
  without it.
- **Keep-job limits are shared by every caller.** Eight active and 32 total
  `kj audio keep` jobs are counted across all callers: one caller's keeps can
  refuse another's, and its refusal says how many are active. A new keep
  evicts the oldest finished job, whoever owns it. Count per owner if players
  other than the House ever hold the verb.

## Deploys of 99a29e30c and 091f3eb38 on zorak: what they surfaced (2026-12-21)

- **A deploy should not wait for the kernel to go idle.** `deploy_check.py prepare` refuses when any turn or operation is in flight, so a restart with work running has no manifest, hold or `after` check; the 091f3eb38 install did the stopped backup and image comparison by hand. Wanted: take the hold, wait a short bounded time for in-flight work to settle, record what is still running, then proceed. A long model call that loses the race is rerun.
- **A turn cancelled by a restart stays cancelled.** `recovery-finish` came back live with `last_stop_reason: cancelled_immediate` and a notification at its tail, and nothing resumed it. Decide whether the kernel tells the context's senpai, or offers a resume.
- **Restart resilience needs a harness off the live kernel.** Kill and stop-with-work cases belong in an end-to-end test with a throwaway kernel, not on zorak.
- **A bridged MCP session answers `not ready: connecting` for about 30 s after a kernel restart**, then reconnects by itself. A client that runs the old `kaijutsu-mcp` keeps it until `/mcp` reconnect.
- **File documents are never collected, and one week of them is most of `kernel.db`.** The stopped backup was 5.6 GB, against about 700 MB after the 2026-09-01 vacuum. `oplog` is 4.1 GB (73%) and `doc_snapshots` 1.2 GB (21%). About 3.3 GB of `oplog` was written in the week of 2026-12-14: 148,410 file documents, each a single `seq = 1` row holding the whole file, 124,055 of them Rust sources with a NULL `path`; one hour on 2026-12-20 (15:00 UTC) wrote 90,763 rows across 90,558 documents. Two rows are about 100 MB each. Compaction (`block_store.rs:1222`, 500 ops or 1 MiB) truncates conversation oplogs and works; a file document's one initial op never reaches it, the cache's LRU (`file_tools/cache.rs`) drops only the in-memory entry, and boot repair deletes only empty file documents. The free list is 29 pages, so a vacuum alone returns almost nothing. Find what read 90,000 files in an hour, decide when a file document that nothing references is deleted, and check references and swap markers before deleting any.
- **Cold contexts and wakes.** See [cold-contexts.md](cold-contexts.md): a ping to a context whose prompt cache has expired should start nothing, and a cold wake is the cheap moment to rotate.

- **A read takes the kernel's database lock to look for an unsaved edit.**
  `FileDocumentCache::read_text` checks `dirty_file_buffers` on every read of
  a path with no buffer. The lookup is by primary key, but it uses the one
  mutex that serializes turns and blocks, so a recursive `grep` takes it once
  per file. Keep the set of marked paths in memory, or let `buffers.db` own
  it (`docs/storage.md`, step 3).

- **`kj diff` does not normalize its path argument.** The buffer cache keys
  on the path string, so `/work//a.txt` or a second spelling of a symlinked
  path misses an open buffer and diffs disk. Resolve the argument the way the
  shell does before the lookup.

- **No test covers the SFTP read event,** and it carries no context: an SFTP
  session has none.

- **`kj system status --storage` scans every page.** On a small fixture it
  took about 10 ms per MB in a debug build; a multi-gigabyte database is
  unmeasured. The planned warning on a jump between two reports is not built.

- **`docs/change-feed.md` does not exist,** though `kaijutsu.capnp` and
  `kj/diff.rs` cite it. Fold what they need into `docs/storage.md` when the
  text-by-read change lands, and fix the citations.

- **The memory file store takes an unbounded size.** `vfs/backends/memory.rs`
  `resize` and the write-extend path allocate whatever size or offset the
  caller gives, so a huge value aborts the process on allocation. It needs a
  size policy. The move, cherry-pick and block-query handlers in the server's
  `rpc.rs` have not been audited for wire integers used in arithmetic.

- **Block rows, before they become what loads.** A rebuild that fails at
  load is logged and the rows stay stale, so the next mutation of that
  document fails on a missing row and poisons it; `apply_block_rows` could
  rewrite the document's rows in the same transaction when `rows_written`
  is 0 or the row write fails. A `block_payloads` row with no `blocks` row is
  not seen by the comparison. The cutover waits on `block_row_divergences`
  staying empty on a deployed kernel; see `docs/storage.md`, "Build order".

- **A failed marker clear after a successful save is reported as a failed
  write.** `settle_clean` returns the error, and `mount_backend` and the file
  tools then call `roll_back_failed_write`, which restores the old text in
  the buffer while disk holds the new text. A restart recovers the old text
  as a swap. A post-write failure needs its own `FlushError` variant so
  callers keep the buffer.

- **Discard and rollback drop the file document before clearing its marker.**
  If the clear fails or the process dies in between, the next start reads
  disk, the marker stays, and the start after that reports a swap of text
  that was already discarded (`discard_swap`, `roll_back_failed_write` with
  no prior buffer).

- **`buffers.db` follow-ups.** A row write that fails blocks the save even
  though the document and marker hold the edit; the error should say the
  edit is safe. `record_buffer_row` clones and hashes the whole text on every
  dirty vi key batch. `editor_close` skips `settle_if_disk_matches` when the
  quit returns that error. `owner` is never written and `base_hash` is never
  compared with disk. `docs/storage.md` still describes `file_buffer_ops`.
  No test kills a process between the steps of an edit or a save.

- **Before a `summarizer` slot is bound on a shared host.** The gloss task
  runs in the worker pool, where a panicking task stops admission for every
  thread; `update_summary` panics on a poisoned document.
  `spawn_user_prompt_gloss` runs before the turn's `catch_unwind`. A model
  gloss containing a gate stamp's marks is taken for the stamp and replaced
  by the next verdict. Gloss rows count in `kj context info` totals and
  `kj context turns`.

- **The server, ACP, app and MCP binaries panic at start when the OTLP
  exporter cannot be built** (`kaijutsu_telemetry::otel_layer`). The TUI
  degrades to local logging through `try_otel_layer`; the others should.

- **`a_picker_placement_verb_authors_no_blocks` (TUI `terminal_fit`) fails
  intermittently** on a loaded host; seen twice on 2026-12-21 on different
  commits.

- **Three tests failed once each under a loaded host on 2026-12-21 and
  passed on rerun:** `rpc_integration::test_execute_returns_immediately`
  (a 500 ms bound), `chomosuke_score_wire::score_observer_publishes_once_for_new_music_on_two_tracks`,
  and `llm::openai::build::tests::dialect_mapping::a_dropped_thinking_budget_warns_once`
  (a `with_default` log capture). Each asserts on timing or on
  thread-local tracing state that a busy run can disturb.

## Deploy of a8b9e9e63 on zorak: what it surfaced (2026-12-17)

- **External commands share the kernel's cgroup.** Host commands that kaish
  starts (`cargo test` from a kohai) run inside the kernel unit's cgroup.
  The unit's memory peak (36 GB, cache and anon not separable afterwards)
  came from them, not from the kernel heap (about 0.7 GB anon). The new
  Monty guard (`MemoryMax=40G`, `OOMPolicy=continue`) therefore bounds
  builds too, and an OOM kill picks the largest process. Give external
  commands their own transient scope or sub-cgroup with its own limits,
  so the kernel's bound covers only the kernel and its in-process guests.
- **Gate statement redemption fails closed on a label mismatch.** Reported
  by Astra after the deploy, not yet reproduced: redeeming a
  `statement_digest` for `kj transport list | head -3` failed with
  `gate.unavailable` because the stored label came from an earlier compound
  command, while the redemption presented a different compound command
  containing the same pipeline. Failing closed is correct; matching the
  label of the wrong statement is the bug.
- **`kj transport list` is unreachable without the transport authority.**
  `kj/transport.rs` lets `list` run without the capability check ("a
  context that can't drive the beat can still see what's on it"), but
  `house::allows` (`kj/house.rs`) refuses the whole verb first, so banto,
  senpai and kohai cannot list tracks. Decide which intent stands.
## Android client & kaijutsu-notify follow-up (2026-12-16)

`docs/android.md` owns the design. First live Pixel Tablet slice and `kaijutsu-notify` daemon are in; open work to forward-engineer next:

- **Wire Rust `LocalDraft` over JNI.** Kotlin currently mirrors draft phase/revision tracking in `MainActivity.kt` instead of calling `kaijutsu-android-core::draft::LocalDraft` directly (`crates/kaijutsu-android-core/src/jni_bridge.rs`).
- **Persist pending reconciliation state across process death.** `SessionInner::pending` is in-memory only (`crates/kaijutsu-android-core/src/session.rs`); persist pending submissions to app storage so `OutcomeUnknown` reconciles cleanly after an Android process kill.
- **Re-seed speech baseline without silencing an active turn.** `FreshReplyTracker::seed_baseline` marks `Status::Running` replies as seen (`crates/kaijutsu-android-core/src/projection.rs`), so reconnecting mid-turn can suppress TTS when that reply finishes.
- **Speech fallback & on-device verification.** Verify ML Kit GenAI Speech model download/availability on Pixel 11 Pro and Pixel Tablet in airplane mode, add a verified `SpeechRecognizer.createOnDeviceSpeechRecognizer` fallback (no cloud fallback), and add fake-recognizer Kotlin piano-test coverage.
- **Transcript & tablet UX polish.** Add jump-to-bottom button when scrolled up, context lineage grouping, Quick `kj` sheet (`execute_kj`), and Ledger detail/remember/escalate overflow.
- **`kaijutsu-notify` durability & timezone.** Track per-context block version watermarks across reconnects and `RecvError::Lagged` (`crates/kaijutsu-notify/src/main.rs`) so pages written while offline are not missed, and add an explicit `--quiet-tz` flag instead of evaluating quiet hours in the daemon host's local timezone.

## Stored objects: what open, recorded reads leave open (2026-12-20)

- **Some reads leave no row.** A file tool read or `kj cp` of a `/v/cas` path, a listing or stat of `/v/cas` (including the RPC `Vfs` `snapshot` and `getattr`), and the kernel's own reads for a verb or a turn (media hydration, `kj audio render`, `kj play`, track playback, council evidence) are not recorded and do not consult `reads_cas`. The file tool and `kj cp` read through `MountTable`, which has no caller; recording them needs the caller at that seam (`runtime/mount_backend.rs` does it for kaish).
- **Nothing watches the record.** `kj cas log` is the only view: no alert, no telemetry counter, no summary by character or by hour. Rows are never pruned, and SFTP writes one per open, so a client that re-fetches an object it does not cache grows the table.
- **The app's retries grow the record.** The app fetches over the RPC `Vfs`, one row per object read. While a track plays, `view/heroic/live.rs` retries a missing score hash every 3 s with no attempt cap, one row per part per retry; `view/heroic/selection.rs` makes up to 3 attempts per selection change. Cap the retries or cache the misses in the app if the table grows.
- **The host root reaches the store's files.** `/` is mounted read-only from the host, guarded only for `authority.toml`, so a `Vfs`, shell or SFTP read of an object's file under the kernel's data directory returns its bytes with no row and no switch; the same mount reaches `kernel.db`. Recording `/v/cas` is not a barrier while that holds; narrowing the root mount (or hiding the data directory from it) is the fix (`server/src/rpc.rs`, the read-only root).
- **MCP `img_block` reads an object's type unrecorded.** It calls `cas.inspect` on a hash the model supplies to check the type is a raster image (`mcp/servers/block.rs`). It reveals only whether a hash exists and its type; route it through `cas_read_allowed` if that matters.
- **Admission is atomic only under the database lock.** `admit_cas_read` reads `reads_cas` and inserts the row as two statements, not a transaction; it holds together because every caller holds the shared `KernelDb` mutex. A caller on another connection would need a transaction.
- **The switch is per reader.** `reads_cas` turns one character's reads off everywhere; it cannot keep one context's objects from another character. Objects carry no owner, so that rule would need one.
- **The log is open.** Any character runs `kj cas log` and sees who read what. Narrow it if the record itself becomes sensitive.

## Character authority: what the first build leaves open (2026-12-14)

- **Fan-out reads each candidate's binding twice per notification.** `emit_for_bindings` checks `may_deliver` per candidate and again at the write (`emit_notification_block_inner`); each is a cached read plus a ceiling attach (`mcp/broker.rs`). Batch or cache per event if notification volume grows.
- **Allow does not diff tools.** A person's `kj binding allow` that lifts a revocation does not announce the returning tools (ToolAdded); the revoke side does announce ToolRemoved (`mcp/broker.rs` `emit_binding_diff`).
- **Denial names no file.** `require_cap` sends an empty converted binding to
  `unbound_denial`, which blames the rc create lifecycle and names neither
  the character, placement, nor `authority.toml` (`kj/mod.rs`).
- **Empty realized binding blocks rotation and rebind.** `has_usable_loadout`
  reads `is_empty()`, which ignores the ceiling; a successor that realizes to
  nothing aborts rotation, and `kj context rebind` refuses a converted
  context whose stored grants the file cuts (`kj/rotate.rs`,
  `kj/context.rs`).
- **Boot repair runs rc for a converted root.**
  `rebind_root_context_if_unbound` calls the create lifecycle instead of
  realizing from the file; entries the scripts do not repeat are lost
  (`kj/character.rs`).
- **MCP bindings show is stored, not effective.** `builtin.bindings.show` and
  the `kj://kernel/tools` `bound` flag ignore ceiling cuts, unlike `kj
  binding show` (`mcp/servers/bindings_builtin.rs`).
- **Guard edge cases.** `AuthorityGuard::new` falls back to the literal rc
  path when `canonicalize` fails; `readdir` does not run `check`, so a
  directory named `authority.toml` lists. The loader checks case variants
  of the file name but not of the character directory, so on a
  case-insensitive host `Amy` can open `rc/amy/authority.toml`.
- **Comparison report.** The read-only file-versus-live-bindings report in
  the rollout is not built yet.
- **Small gaps.** `ceiling_for` treats a performer without a character
  sheet as unconverted instead of denying; the `set_binding`
  notification diff reads `old` from the stored-only cache, so a cold or
  stale cache can emit spurious add/remove notifications.
- **Inert revokes on unconverted contexts.** `revoke_cover` returns `None`
  for `*`, `facade:*`, admin and authorities, so revoking one an
  unconverted context never held prints "revoked" with no effect.
- **Context-scoped names with `:`.** Validation allows `:` in a
  context-scoped server name, but the label does not round-trip through
  `parse_capability` (it parses as a tool), so a recorded revocation of
  that instance covers nothing (`mcp/context_servers.rs`,
  `kj/binding.rs`).
- **A restored file is not a change.** Deleting `authority.toml` (checks
  deny everything) and restoring identical bytes brings back the earlier
  grants and activations without a refresh, because a missing file never
  touches the cache (`authority.rs` `load_tracked`).
- **Revocation-dropped entries are not listed.** `kj binding show` and `kj
  context info` report entries the file cuts but not stored entries a
  revocation denies.
- **Name map keeps revoked tools under `*`.** `effective_stored` and
  `realized_binding` filter `name_map` with a binding that has no
  revocations; harmless for gating, untidy for `show`.
- **No unconvert.** Nothing clears `characters.authority_latched`. Going
  back means writing a file that restates the old loadout, then running
  `kj binding refresh` on each context.
- **A binary rollback drops authority silently.** A pre-authority binary
  serves an upgraded database, and a converted character's rc scripts grant
  again. Nothing reports it.
- **Denial lines run together.** `authority_denial_lines` (`kj/session.rs`)
  ends without a newline, so the create reply appends the next warning to
  the last refusal (`kj/context.rs`).
- **`/config` writes: what read-only leaves open.** Every tree is read-only
  to a character unless `rc/<character>/config-writes.toml` grants it
  (`docs/character-authority.md`, Config writes). Open:
  - `exec` reaches the host as the service's Unix user, past every check.
  - Owner question: `kj rc add` lets a `house` holder install a script the
    rc lifecycle later runs privileged, with `ConfigWrites::Open`; a
    `config-writes.toml` grant covering `/config/rc` is equivalent. The
    shipped `mcp` producer holds `house` and `operator`. `rc add`/`rm` now
    take only canonical script paths, but which characters may install
    lifecycle scripts at all is Amy's call.
  - The checks judge a path, then write it. A link already inside a tree,
    or a directory renamed between the check and the write, is not seen.
    Characters can no longer make or move in links there, but a person's
    links and a mid-write directory rename remain. The fix is on the write
    side: open beneath the tree root with `openat` and `O_NOFOLLOW` per
    component, as `authority.rs` `read_beneath` does for reads.
  - Moving a directory that holds links into a tree is judged as a rename
    of the directory; the links inside it are not inspected.
  - `kj backend set --api-key-file` names any host file; the kernel reads
    it as a key and sends it to the backend's URL, and `kj backend show`
    reports whether it is readable. It is gated by `config-write`, not by
    these checks.
  - `MountTable::config_targets` refuses when its host judgment does not
    finish (a join error); no test reaches that branch.
  - The SFTP and RPC `Vfs` reach is read when the session or capability
    opens; a key demoted mid-session keeps it until it reconnects.
  - An editor session checks its typists at save, not at each keystroke (a
    session opened over RPC asks the connection's key instead). A
    buffer a character edited stays dirty in the shared file cache after a
    refused save, and the next write by someone with reach (the person's
    shell, their own vi save) carries the character's edits to disk.
    Refusing a character's keystrokes on a `/config` buffer would close it.
  - `vi`'s help still shows a stance script as its example; only a person
    or a granted character can save it.
  - The kernel's state directories are hidden by path at boot. A database
    copied elsewhere (a person's `kj db backup` output) is served like any file, and an
    `auth.db` a server config places outside these directories is not.
  - The state is hidden from the person too: the mount guard sees no
    caller. A person reads it on the host.
  - The runtime `mount` RPC guards a new mount's authority files but not
    the kernel state; the table is frozen after boot, so it adds none today.

## Monty lab: what the first experiment leaves open (2026-12-16)

- **Guest cancellation is untested.** `cancellation_reaches_both_calls`
  (`tests/monty_lab.rs`) passes on the broker's own cancellation race in
  `call_tool`, whether or not the guest sees the token
  (`bin/monty_lab/guest.rs`). Nothing checks that admission is released or
  that a request after a cancel succeeds. If the guest finishes first, the
  test panics on a null `error` instead of failing.
- **The value bound is off by one for a root container.** The root counts
  as one of the 128 visits, so a 128-item list is refused;
  `monty-lab.md` says 128 values (`guest.rs` `project`).
- **The builtin keeps its construction context.** The shell registers
  `monty` with the context it was built for (`runtime/context_shell.rs`),
  so after `kj context switch` it checks the old context's binding.
- **The lab has no authority service.** `Kernel::new_monty_lab` never
  reaches `register_builtin_mcp_servers`, which installs it, so the lab
  tests run no ceiling or revocation check on `builtin.monty`.
- **The council misreads `monty`.** With the server experiment on, a
  writable shell registers `monty` beyond `CONTEXT_SHELL_BUILTINS`
  (`runtime/context_shell.rs`), so the council's shell case classifies it
  as a tool or refused command, not a kaijutsu builtin
  (`council/shell_case.rs`).
- **A stuck guest holds the permit and can stall shutdown.** The worker
  thread's runtime waits for a blocking task that keeps running after its
  caller gave up (`runtime/worker.rs`, `Kernel::shutdown_runtime_worker`).
- **Untested wiring.** No test covers `--monty-experiment` reaching
  `SshServerConfig` (`kaijutsu-server/src/main.rs`), the guest's own
  shell-grant check (always preceded by the broker's), or that `compute`
  sets no memory limit when unarmed (`monty/guest.rs`).
- **Reader errors end the run.** A malformed or oversized request line
  exits 1 instead of answering with a per-request error, and lines after
  the sixteenth are ignored without notice (`bin/monty_lab/main.rs`).

## Client status and console follow-up (2026-12-13)

- **Old console label migration.** A pre-fold database with both a model
  `ROOT` and a different live `console` refuses writable open. Offline kj
  also opens through the migration. Provide a recovery path for that old
  schema before suggesting a relabel with kj.
- **Watcher scope.** Check shell redirection, inherited bindings, review
  authority and indirect delegation before enabling unattended supervision.
  Revisit host key rotation independently of the console rename.

- **Narrow review cards.** Check the Bevy block border with a held shell call
  and a long caption. Clip the caption before it can obscure the bottom stroke.

## Tool loading: what S0, S1, and S1b leave open (2026-12-03)

`docs/tools.md` owns the design; S2 onward are its slices.
- **The loaded read-back evaluates with the caller's principal.**
  `bound_with_nothing_loaded` and `kj tool list` list bound tools as the
  caller, while turns list them as the requester, so a `ListTools` hook with
  `match_principal` could make them disagree.
- **Loads on a not-yet-running instance pass create and rotate.** They refuse
  at turn time (naming the instance), by design for externals that start
  later.
- **Only kohai loads `done`.** senpai, banto, and person bind no
  `builtin.turn`, so an autonomous turn there still ends on a text reply. If
  turns there should close with `done`, bind and load it in their rc.
- **`session_scenario` silences the kohai `done` lifecycle.** The shipped
  `kohai/done/S10-notify.kai` wakes the senpai when a lane's turn ends, which
  spent banto's scripted mock turns at a racy moment, so the scenario writes
  a no-op over it. The senpai wake is not covered there; a scripted banto
  turn for the wake would restore it.
- **Deploy.** `rc reseed` leaves live rc files that differ from the seed
  alone. A context created from a live `S10-binding.kai` without its
  `kj tool load` lines now warns at create and refuses rotation, but
  `reseed` itself does not name the differing binding. Contexts made before
  this change refuse until rotated or archived.
- **`rc reseed --force` retires a directory characters still run.** On zorak
  the `kohai` and `coder` characters still named rc dir `coder` after the
  rename to `kohai`, and `--force` moved `coder/` aside, so `kj context
  create kohai` refused until `kj character set kohai --rc kohai`. The rename
  left no `rc_dir_renamed` migration as `director`→`banto` did; reseed could
  refuse or name the characters before moving a directory they run.

- **A live root in a worker seat cannot `kj context create`.** The dispatch
  gate's live-root arm covers Archive and Rotate, not Create
  (`kj/context.rs` `dispatch_context`), so the exemption in `context_create`
  is reachable only from a senpai seat or `kj session attach`. Drive scope
  has no live-root arm either.
- **`kj session attach`'s committed-context fallback can bind a foreign
  context** when a create is refused before its insert and another writer
  took the label in between (`kj/session.rs`); the attach lock does not
  serialize `kj context create` (kaibo review).
- **Characters left on rc dir `coder`: migrate or not? (needs Amy).**
  `RC_DIR_RENAMES` (`kernel_db/migrate_rc_dir.rs`) still maps
  `default`→`coder`, a directory that no longer ships, and nothing moves a
  character off `coder`. A `coder`→`kohai` migration at database open was
  tried and dropped: `contrib/agent-dev/bootstrap.sh` creates
  `$project-coder --rc coder` on purpose with its own overlay and
  `[rc.coder]` gate layer, which a rename would silently break, and it would
  run before the reseed guard could see the character. A host's `[rc.coder]`
  gate sections apply to nobody once contexts run `kohai` (only a warning).

## kaijutsu-mcp stdio bridge: what deleting service mode leaves open (2026-11-27)
- `tests/mrtr_tasks.rs` `on_cancelled_cancels_matching_inflight_token` seeds
  the in-flight map by hand (`track_inflight_token`). Drive it through a real
  `call_tool` once a test tool can block, then cancel by the call's real
  `RequestId`.
- `subscriptions` polls the remote `drift_queue` every 2 s and on each
  change-watch wake, once per drift-subscribed stream (`lib.rs`
  `poll_remote_drifts`). Share one poll per context, or push drift from a
  kernel event; test that two streams cost one RPC per tick.
- A drift resource read consumes drifts (`drift_cancel` remotely,
  `drain_local_drifts` locally). Decide whether a read is idempotent; if so,
  move consumption to an explicit acknowledgment.
- Hook drift into a subagent's child context: an immediate (non `--stage`)
  `kj drift push` into a bound subagent's child is never delivered by hooks in
  remote mode. The MCP client's block subscription covers only the joined top
  context, so `drain_local_drifts(child)` is always empty; only staged drift
  reaches a child. Fix by watching the child while its binding is live, or by
  fetching the child's drift blocks on demand. `session_mirror_e2e.rs` pins
  today's behavior. Unknown: a typed subagent's tool hooks must carry
  `agent_type`, else `is_helper` routes them to the `misc` child.
- `maybe_inject_drift` drains local drift before awaiting the staged queue;
  a hook-budget timeout in between drops the drained lines. A failed
  `drift_cancel` after a staged drift is copied delivers it again next hook.
- A staged drift whose target is archived (`SessionEnd` with `/clear`) stays
  queued until `kj drift flush` requeues it toward dead-letter. Decide whether
  archiving a context cancels or redirects its staged drift.

## Agent session mirror: what the rewrite leaves open (2026-11-28)
- **Unverified live.** Which session id Claude Code's `SessionEnd` carries on
  `/clear` (the bridge assumes the ending one, per the hook docs), and
  whether `~/.claude/sessions/<pid>.json` updates its `sessionId` after
  `/clear`. Check both against real payloads once the new bridge runs.

## Kernel MCP client: what the hardening pass leaves open (2026-11-27)
- The client no longer advertises elicitation, because nothing answers it.
  Advertise it again when a responder routes the request to a person or the
  ledger (`handle_elicitation` in `mcp/servers/external.rs` stays for
  in-task requests).
- External MCP servers never reconnect: a `Down` server stays down
  (`mcp/servers/external.rs`, `mark_down`). A `subscriptions/listen` stream
  re-opens only on the same live peer; a reconnect must re-open them all.
- `subscribe` racing `shutdown` (the `closed` flag) has no deterministic
  test; only a multi-thread interleave between `open_listen` returning and
  the insert exposes it.

## Boards: what is left open

From reviews of the board slices (`docs/board.md`):

- A topic and its first post are still two writes. A slug race (concurrent posts colliding on `idx_board_topics_slug`) cleans up its orphan `DocKind::Topic` document, but the loser errors; a failed `open_board_post_ask` after `create_document_with_held_block` can still leave the orphan (`kj/board/write.rs`, `kj/board/settle.rs`). Atomic creation needs a `BlockStore` entry point built on `accept_locked_recorded`. The held path opens the ask after the block is held. A denied topic's only post keeps its slug.
- **Slice 4 (`kj handoff` migration).** Intentionally deferred until `kj board` has live mileage: route `<char>/handoff` through boards, update `S16-handoff.kai`, move continuation close to `kj context signoff`, migrate `handoff_ctx` rows, and delete `kj/handoff.rs`.
- **Plain `kj context archive <senpai>` archives the context board** when no other live context holds `board_id`, even if live kohai still address it via `.senpai` (rotation is safe because the successor receives `board_id` first).
- **`kj board read --include-hidden` and `kj ledger list` previews** show pending held posts to non-moderators (`kj/board/read.rs`); gate `--include-hidden` or split `--include-held` for moderators/authors if stricter visibility is wanted.
- **Neo Boards guide.** The app can jump to Chomosuke’s recent notes and return to the post the player was reading. A guide that points to another board needs a way to name the source topic and post in its note. Heroic could then lead a player from a selected performer to the relevant handoff or observation. An “enhance” action would need the same source reference.

## Rotation and the deferred signoff

A rotation asked for inside a context's own running turn now defers its archive to that turn's end: the turn takes one more inference with only `done` offered, then the `archive` lifecycle runs and one transaction archives the predecessor and moves its label, ring seat, and handoff pointer (`docs/contexts.md`, "Rotation, handoffs, and archive"). A cold review of that change raised nine findings; its three blockers are fixed. Open:

- **Save a compaction when a context passes its character's cap** (Amy, 2026-12-23). Past `--context-cap`, the kernel would write a compaction by itself, ideally while the prompt cache is still warm, and archive it. A separate decision later continues from it or leaves it archived; nothing replaces the live context by itself. `compact_conversation` (`kj/rotate.rs`) has the selection and the summary, but it writes into a successor. Open: what runs it (turn end, or a tick before the cache expires), what refreshes it as the context grows, and who decides to use it. Today the cap only sets the percentage and the 90% warning.
- **Old rotation receipts still read as system instructions.** Receipts written before they carried a typed payload (`kernel.rotate`; `kj/rotate.rs`, `write_receipt`) are payload-less `(System, Notification)` blocks by the system principal, the shape of a kernel instruction, so existing contexts still send them as system or developer text. Nothing but the note's wording tells them apart from a real instruction, so there is no migration; `kj stage exclude '<id>'` drops one.
- **Other informational notices still hydrate as kernel instructions** (kaibo, 2026-12-15). Payload-less `(System, Notification)` blocks by the system principal that inform rather than instruct: `kj ping`'s notice (`kj/ping.rs`, deliberate per its module doc), the workspace-diff publishing fault (`runtime/command.rs`), and `note_handoff` / `kj handoff note` and rc `kj block create` notifications when the actor is the system principal (a beat-driven `rotate` lifecycle's S16-S18 notices). The completion and watch notices are deliberate instructions and pinned by tests. Each needs a decision, then a typed payload like the rotation receipts.
- **A parented notification is published after its parent, not where it landed.** `insert_notification_block_as` and `insert_resource_block_as` (`block_store.rs`) publish `after_id = parent` while the document appends at the tail, so a client mirror places a notification whose parent is not the last block next to its parent until it refetches. Unparented inserts are anchored correctly by `anchor_inserts`.
- **The unsettled-rotation abandon can skip** (kaibo, 2026-12-06). `abandon_unsettled_rotation` (`kj/rotate.rs`) returns when the context's rotation slot is busy or the recorded successor differs (two orphan rows; `pending_rotation_successor` returns the oldest), and the channel message is gone: the successor stays live and unlabeled, with no notice, until the next rotation or start. It also runs its SQLite and block writes on a tokio worker while holding the slot, so a concurrent `kj context rotate` refuses meanwhile.
- **Only `kj wait` counts a settling rotation as in flight.** The ACP quiet poll, `kj drive --if-idle`, and `kj context info` read `turn_in_flight` alone; and a `Reserved` rotation on the immediate path (create and archive lifecycles running) reads as idle to `kj wait` too.
- **`take_rotation` writes `Settling` before it matches** (`runtime/turn_state.rs`), so a `Reserved` or `Settling` arm would leave a `Settling` entry no guard clears. Unreachable today: only `Pending` carries an owner.
- A crash between `--migrate`/`--compact` copying the successor document and
  the row transaction leaves an orphan Conversation document. The error paths
  delete it, but no boot sweep covers the crash window; row-first needs
  `publish_fork` to accept an existing documents row.
- `BeatScheduler.departed` keeps one `Attachment` per context that left a
  track until it attaches there again or the track is deleted; an archived
  context's entry stays for the life of the process.
- The `rotate` lifecycle runs after the scheduler's horizon detach, so
  `transport_env` gives the script no `KJ_TRACK`, `KJ_PULSE`, or other
  transport variables (`beat.rs` `fire_lifecycle`).
- The deferred settlement path's re-attach (`settle_rotation_steps` with
  `detached = true`) has no beat-wired test.
- **A prompt that lands during the signoff call rides it.** The kernel instruction that asks for the signoff delivers with any pending input, so a person's submit becomes part of the farewell and its wake is spent. Only a rotation with `--migrate` carries a conversation forward, so that prompt is not answered by the successor. Decide whether the signoff should deliver no input, leaving the submit to fail loudly instead.
- **A rotation aimed at another context still archives mid-turn.** A senpai rotating a busy kohai, or a person rotating another context, keeps the immediate path: the target's turn sees an archived context and its next tool call is refused. Deferring those rotations would put the signoff call in a turn whose caller is not the rotation's caller.
- **Who asked is read from the context lock, not the call's origin.** A shell in the rotating context that is not the turn's own tool call (a person attached to the same context) also asks the running turn for a signoff. `CallContext.tool_call` is `Some` only for a model tool call, and `ShellIdentity` and `KjBuiltin` discard it; threading it through would make the origin exact.
- **The `done` verb and the archive lifecycle can overlap.** The `done` verb is queued while the predecessor is still live and the archive lifecycle then runs inline, so the worker pool may run both scripts for the same context at once. Ordering within each is unchanged.
- **The signoff's `done` answers from the registered `builtin.turn` server directly,** not through the broker, so a loadout that omits the instance cannot refuse it and a colliding `done` cannot intercept it. Broker hooks do not run for that call.
- **A deferral can arrive at a turn that is already stopping**, or after the signoff decision but before ingress closes, so the settlement archives with no signoff call even though the command reported one would happen (`src/runtime/turn_state.rs`, `src/runtime/llm_stream.rs`).

## Tui: what is left open

- The server's `FlowBusStatusReceiver` resubscribe loop is uncapped, though
  unreachable in practice (`rpc.rs`; kaibo). The tui's own rehydrate reruns
  are capped at three in a row (`run/feeds.rs`).
- **A hot context whose hydrate always fails** is retried on every 5 s refresh
  forever, re-posting "cannot watch X".
- **`Feeds::stop` does not remove the id from `hydrating`**, so a context
  released mid-round cannot be re-hydrated until that answer lands (self-heals
  within 5 s).
- **`StageModel::hydrate_error` is one slot**; a second failure overwrites the
  first.
- The stage and picker hard-code `BEATS_PER_BAR` (4) for bar.beat.
  `TrackInfo.beats_per_phrase` is phrase length, not beats per bar, so it
  cannot stand in; a real beats-per-bar needs the kernel to report it.
- Lane L6 items not taken today: F6.9, F6.10, F6.13, F6.15, and blank-line
  drift in `run/terminal.rs` and `signals.rs`.
- **The picker failure is unexplained.** After Enter on the picker row, `switch_seat` never reached the kernel.
- **A draft that survives a shell submit is hidden from its submitter.**
- The kernel carries OpenTelemetry 0.31 (`kaish-opentelemetry`, for kaish
  0.19's context bridge) beside the workspace's 0.33. Drop the second copy
  when kaish moves to 0.33.

## Context HUD and streaming: what the review pass leaves open (2026-11-27)
- listContexts still resolves each context's gate judge one at a time
  (`hud.rs` `build_context_huds`: `performer_of`, then `gate_judge` through
  `resolve_guardian_with_config`, several queries each). Measured at about
  160us per context in a debug build (49ms for 300); batching `held_refusal`
  did not move it. Fixing it means batching guardian resolution itself.
  Probe: `hud_assembly_time_for_300_contexts` (ignored).
- `KernelHudStore` keeps `last_vibe`, `last_tps`, and `last_entropy` for a
  live context until it archives; decay them if they should not outlast a
  quiet context.

## Approval UX and `gate.toml` ergonomics (2026-11-24)

- **Council gate stdin visibility.** The gate's judge sees only `exec_source`, not a command's stdin.
- **Frequent `'t a'` approvals in interactive use.** Amy is hitting too many manual `'t a'` approvals during normal banto/senpai/kohai work; needs a design discussion on how to reduce approval friction (e.g., broader safe defaults, scoped standing rules, or board/handoff scoping across senpai/kohai) without weakening the turn-identity / auth model (`docs/approval-identity.md`).

---

## App

Layout, rendering, and client-boundary follow-ups.

- **Neo rich workspace and temporal scene.** The visible workspace now
  previews declared and detected diffs independently of the transcript and
  links creation receipts to their source artifacts. Other rich artifact surfaces still need a rendering input boundary:
  current panes share the focused `MainCell`, geometry, and scroll. Neo
  presents patches and events as stacks of cards beside the dialogue.
  Showing execution duration or a scheduled target needs an execution or
  scheduling record that carries those times.
- **Narrow dock labels collide.** At 640px the header and footer labels overlap
  even though the conversation and Neo panels fit. Give dock labels a width
  budget and elide lower-priority status before they cover navigation hints.
- **Waiting attention.** Amy wants waiting on approval or execution to be
  able to remain animated while blocked, distinct from finite error
  attention. Deferred until the ledger and execution states can drive the
  treatment consistently across captions and panels.
- **Border glow does not follow border opacity.** In
  `assets/shaders/surface_chrome.wgsl`, edge-glow RGB omits the configured
  color alpha while output alpha includes it, despite the documented
  premultiplied blend contract. The legacy `block_fx.wesl` uses the same
  formula. Low-opacity borders can therefore retain bright glow. Decide
  whether glow is deliberately emissive, then verify opacity sweeps in the
  rendered conversation before changing the blend.
- **Dock heights shrink with the content area.** North and South request
  40px and 32px but retain default flex shrink. In a 1280×720 live preview,
  the conversation received 655px instead of 648px. Check fixed dock
  heights and content-area sizing together before changing the vertical
  layout policy.
- **Pending ask receipt status.** The desktop's open `shell` ask `01a20b2c` had a receipt displayed as `Error` after app restart, while the ask remained pending. Audit the durable status and server repair path; `runtime/command.rs` already tests replacement of a `Waiting` placeholder. The app must use the live ledger association for waiting presentation. Today five client sites join the ask ledger to override the block status with `Waiting`: `view/surface/chrome.rs:380`, `view/surface/content.rs:380`, `ui/dock.rs:3070`, `input/systems.rs:290`, and `view/neo/mod.rs:165`. Once the kernel carries a durable waiting status, delete `waiting_on_asks`, `pending_tool_ask`, and the five joins. `sync_block_chrome` also rebuilds the map every frame with no `ledger.is_changed()` gate.
- **The kernel should stamp artifact provenance** (`crates/kaijutsu-app/src/view/neo/model.rs:109-130`). The Workbench-to-History link still finds the creating call by parsing kaish source with `kaish_kernel::parser::parse` and matching creator tool names in `creator_type` (`diff_block`, `svg_block`, `abc_block`, `img_block*`), and it reparses each shell row on every Records rebuild. Stamp the creating call on the artifact block, as command diffs already do through `parent_id`, read that, then delete `created_artifact`, `creator_type`, and the app's `kaish-kernel` dependency (`crates/kaijutsu-app/Cargo.toml:38`). This is the only app use of `kaish_kernel`.
- **Heroic still rebuilds per frame what the review named.** The mesh and material writes now skip assets whose values are unchanged, but `sync_heroic_state` (`view/heroic/live.rs:331-515`) still clones every performer's state each frame, the road, notes, and glider meshes are still built on the CPU each frame before the comparison, and the sun, fire, and hill materials (`environment.rs:325-400`) are still written each frame. Derive the roster on `is_changed()` and key the glass mesh on layout, selection, and camera distance.

## Heroic view follow-ups

- A sustained chord can span several faces of the Time Well score. Only its attack carries a notehead, so the following faces can look silent from the rail. Try a tied continuation at each barline with the rehearsal pads holding a chord for sixteen beats.
- Live kernel work updates still poll `kj transport work --track <id>` at 1 Hz via `execute_kj_quiet` (`view/heroic/live.rs`); a dedicated work-status wire event + measured performer lead field remains future work (`docs/newui.md`, "The live driver").
- Work records identify the performer by principal. When two contexts on a track share a performer, Heroic shows both lanes and leaves their work unassigned. Context-level attribution needs the originating context on the record.
- Audio spectrum hills currently derive 16-band energy from beat crossings and `RenderCue` onsets rather than FFT of mixed audio frames.
- Heroic demo/test scenarios should be driven via a kernel/fixture script that creates and plays real tracks over RPC rather than a client-side fake driver (`view/heroic/fake.rs` removed).
- Council `/decide` turns currently emit only the final chosen ABC text block without persisting per-slot pooled option probability distributions on the block or `WorkStatus`, so Heroic has no candidate probability bars; the unwritten `HeroicPerformer.candidates` scaffold was deleted (2026-12-06) and comes back with a producer once decision weights cross the wire.

## Shell output a model reads: what the preview-limit change leaves open (2026-11-19)

- **kaish `--json` prints the output tree, not `.data`.** `seq 1 3 --json` prints `["1","2","3"]` while its `.data` is `[1,2,3]` (`apply_output_format` in kaish-types prefers `.output` over `.data`). A kaish change, under its compatibility promises.
- **`[data]` is chosen by content.** `ShellEnvelope::prints_data` leaves it out when stdout is `data` as JSON or prints its scalars one per line; anything else still sends it. A `kj` verb whose printed text carries what the model needs (`kj vi`, `kj block append` keep the buffer and length only in `data`) could print it and drop the line.
- **The MCP shell tool still sends the whole envelope** (stdout and `data` both) to MCP clients such as Claude Code (`kaijutsu-mcp`).
- **`kj block read <id>` shows a model only its metadata over MCP `shell`.** The reply is `{block_id, total_lines, content_length}`; the block text is in stdout. `shell_text` (`kaijutsu-mcp/src/lib.rs:334-337`) renders the structured `data` in place of stdout whenever `data` is not stdout split into lines. `kj block read --no-line-numbers <id> | cat` prints the text. Decide whether the verb's `data` should carry the text, or `shell_text` should append stdout when both exist.
- **`kj help` is budgeted against the default limit** (`HELP_BUDGET_BYTES` in `kj/mod.rs`), so a model with `--preview-kib` under 8 has its `kj help` cut.
- **stdout and stderr together can pass the broker's 64 KiB shell budget** even at 40 KiB, and the broker then cuts the envelope with no `/v/cas` copy. `--preview-kib` stops at 48 for the same reason.
- **Stale documentation references.** About 2,000 code comments still point at docs the consolidation (44a0a8cc, 46e12db4) removed or folded (e.g., `docs/timewell.md`); only the shell output and heroic/theme paths were cleaned up.

## Context shadows: what the description slice leaves open

- **No RPC and no asynchronous delivery.** `kj shadow describe` waits up to `DESCRIBE_TIMEOUT` (120 seconds) and prints the description. The app and tui need a request that returns at once, and a rendition that arrives through the change feed when it is ready (`docs/contexts.md`).
- **A shadow keeps the `image` slot it was made with.** A character's later `kj character slot set <name> image ...` reaches a new shadow only after the old one is archived. The maker in the index is the shadow's own slot, so the key stays truthful. A rotation of the source does not yet carry its description shadow to the successor (`docs/contexts.md`).
- **Simultaneous misses both call the model.** Two requests for one key that both miss the index each pay for a description. The second one is linked and not indexed, so its shadow holds a rendition the key does not name.
- **A failed commit stops the shadow's document.** A rendition whose link or index row cannot be written fails the request and leaves no block, and the shadow's document refuses writes until the kernel restarts (the rule of `BlockStore::append_block_recorded`).
- **A reused copy names no original.** The copy has its own link to its source block and no row that names the rendition it was copied from. The index keeps naming the original rendition after its shadow is archived; it still serves, since archive keeps blocks. If the indexed rendition block itself is deleted (`BlockStore::delete_block` / document deletion), `rendition_text` fails rather than recomputing because `shadow_renditions`/`rendition_index` are not pruned on block deletion.
- **Presets and spans have no writer.** `preset` in `rendition_index` is empty, and `span_start` and `span_end` are NULL.
- **`kj shadow describe` reads `image/*` only;** Claude and the OpenAI-compatible providers send images only (`video` and `audio` slot routing works on turns for Gemini and council backends). Media-role slots also enforce `requires_slot_output_limit` when copying onto every newly created context (`kernel_db/context_characters.rs`, `requires_slot_output_limit`), even text-only turns that never invoke `kj shadow describe`.
- **The turn path guards one kind.** `chat_turn_refusal` refuses a description shadow's chat turn; a judge shadow still relies on its slot having no `max_tokens`.

## Control lists: what the first slice leaves open

- **No kernel-level check of the vector.** `kj context control add` checks the id's shape only. A vector made for other weights, or an unknown id, reaches the server and fails the turn there. A `check` against the council objects route at `add` time would fail earlier.
- **Fork filters do not name the list.** `kj fork` copies it in every preset; a `spawn` preset child that should start plain has to `kj context control clear`.
- **A model that stops declaring `control_vectors` is found late.** The identity is read again only after a `thinking` refusal or when it is 600 s old, so for that long each turn reaches the server and fails there.
- **The prefix sensor ignores the list.** `SentPrefix::of` fingerprints the system, tools, and messages, so a turn whose only change is its control list reports no divergence, although the server feeds the context again.
- **No way to list the vectors a server holds.** nagaya has no object listing. The nagaya web UI keeps its vectors' names in browser storage and leases the ids as keep owner `nagaya-web`, so `GET /v1/nagaya/keeps/nagaya-web` lists ids without names. A vector's safetensors header names its `model` and `weight_hash`, which a ranged read could show. Direction (Amy, 2026-11-15): the nagaya will store named references, "probably simple kv style. needs some considerations so it'll be later." Until then, `kj context control add` takes raw ids.
- **Objects are per node.** A vector made on spaceghost is a 404 on zorak's nagaya, and the control-vectors route is not in zorak's cluster forward list. A generation forwarded through zorak does read an object put on zorak: on 2026-11-15 a PNG put on zorak reached `lfm3-omni` on spaceghost (`usage.media.read` 1 object, 6,479 bytes). Whether a forwarded generation carries `control` is untested.

## Council

### Client and objects (`kaijutsu-council`)

From kaibo (deepseek) on `kaijutsu-council`:

- **Object reads are whole.** `get_object` sends no `Range` and buffers the whole object, while `object_bytes` on the nagaya is 8 GiB. Media for omni turns is small; a large object needs ranged or streamed reads.
- **A HEAD 404 has no body.** `has_object` cannot tell a server without the objects route from an absent object; its caller checks the identity's `objects` capability first.
- **Media blocks: producers still make images only.** `ContentType::Media` holds a CAS hash of an image, audio, or video object, and the turn path takes its real type from the CAS record (`resolve_media_blocks_from_cas`). The attach paths validate image bytes by magic number; no producer sniffs audio or video bytes. `kj block create --content-type audio/*|video/*` takes a hash whose CAS record has that type, and is the only way an audio block reaches a model today. A derived sibling of an `audio/*` timeline cell (including `audio/midi`) is a `Media` block, but it is stamped ephemeral, so hydration never shows it to a model.
- **No byte limit on audio or video blocks.** The 5 MiB cap lives only in the image attach path (`MAX_ATTACHED_IMAGE_BYTES`, `mcp/servers/block.rs`); `kj block create --content-type video/mp4` checks the CAS record and no size, and the resolver encodes the whole object.
- **Audio and video bytes sit base64 in memory per turn.** The resolver fills `data_base64` for every media block, and `MediaBase64Cache` is bounded by entry count, not bytes, so a few long clips can hold far more than a few screenshots.
- **One Responses request holds about 23 minutes of audio.** `openai/responses/audio.rs` keeps the newest clips and leaves a marker for the rest. Only WAV length is measured; other formats are estimated from their size at 32 kbit/s, so several long MP3s can be left out early. Each clip left out changes the history, so that request is sent whole.
- **Media past a request's limit is dropped one part at a time.** `llm/media_fit.rs` keeps the newest 20 images for Claude and 16 MB for Gemini. Past the limit, each new part turns one more old part into a marker, which moves the history early and misses the cache. Dropping several at once would miss less often. Rotation clears it.
- **Images still need an `image` slot on chat-completions backends.** `Provider::model_reads_images` answers for the providers whose models all read images. A `backend_models` column that says what a model reads would cover the rest.
- **Audio costs tokens by the second.** `estimate_tokens` charges every audio or video block the flat `ESTIMATED_TOKENS_PER_AUDIO_VIDEO`, and it sees the type only once the resolver has run; an unresolved block counts as an image. `prefix::edit_cost`, behind the cost notes of `kj stage exclude` and `kj fork`, estimates unresolved hydration, so it charges audio and video as images.
- **The `images` fork filter drops audio and video too.** `kj fork --drop images` matches every Asset `Media` block; the filter name still says image.
- **Kaijutsu's CAS ids are 128 bits.** `ContentHash` keeps half of BLAKE3, so every council object id is computed again from the bytes.
- **Continuations replay a cut reply as closed.** The contract marks a reply cut by `max_tokens` open, and a reply to an open message takes its place. The kernel sets `open: false` in its projection and ignores `GenerationDone.context`, so the server appends a new message instead.

### Backend

- **Liveness during a long `call` phase.** A slow served model writing a long call can reach the runtime's 120 s idle timeout.
- **Media.** `lfm3-omni` reads images, audio and video and writes audio. The provider sends each media part the served model reads as an object: on 2026-11-17 an `audio/wav` asset block (`kj cas put`, then `kj block create --role asset --kind text --content-type audio/wav --content <hash>`) reached `lfm3-omni` on a generation turn, which described a 16-note clip and a 2-note clip differently. Video in is untested. Nothing carries audio out: the request sends no `output` and the reply reads none.
- **lfm3 on tool loops.** A 1.7B model is weaker than Gemma 4 on long tool loops.

### House rules, objects, and verbs

- **House rules deadline.** An edited `AGENTS.md` or changed reviewers reach the council at the next decision, not at rotation: seats are built once at create/fork and not re-built until decision deadlines.
- **Objects and provider file handles.** Kaijutsu needs its own CAS-backed facade and provider handle maps for blake3 ids and file URIs.
- **Verbs beyond `build`.** Candidates: `status`, manual house-rules rebuilds, and `decisions`.

### `thinking` and OpenAI-compatible client audits

- `judge_one` reads the identity twice for one decision, risking mismatched `thinking` values if caches drop between reads.
- Claude Opus thinking budget mismatches, unknown stop reasons, parallel tool call ID collisions, and missing error classifications.

### v2 client and gate

- **Queue seats & specs:** Past decisions are not replayed as call/result pairs; seats miss native spec instructions and input labels; custom specs get no examples.
- **Request IDs & reachability:** Successful calls log no request IDs; pin sweeps keep seats without checking server/model reachability.
- **Observation lock:** Observations share the sync lock with decisions, risking "deadline passed during prepare" misses under slow preparation.
- **Collected allow & decision records:** Redeemed asks with no shell operation remain unsettled permanently; decision records do not durably store report stops.
- **Additional gateway hazards:** `timeout_ms` represents the whole deadline rather than remaining time; observations run regardless of decision outcome.

## vi registers: what sharing leaves open (2026-11-10)

A player's text registers are shared through the kernel's register store: compose in the tui and the app and the kernel's vi sessions replay one another's writes (`docs/input.md`). Amy's bar: "the register works for my common workflow of yy/dd/p". Open:

- **A client without `onRegisterWrite` can lose its editor pushes.** It answers the new callback method with an unimplemented error, which the server's editor bridge counts as a callback failure; 15 s of continuous failures reap the bridge. State pushes that succeed reset the streak, so the risk is a mixed-version deploy, not a steady state.
- **`registers_put` holds the editor sessions lock across one synchronous SQLite write.**
- **A key that writes more than once is recorded as its net change.** A macro running `"ayy"byy` with the same text is recorded as the first write, and older ring rows stay in the table until the next delete.
- **A write to `"1`–`"9` by name (`"1yy`) is replayed as a delete.**
- **`:regpull` replaces recorded macros** in `"a`–`"z`.
- **The app sends writes made before it connected** once its writer starts, so they reach the kernel without being asked for.
- **A refused `registersPut` leaves the kernel's copy behind** the client's registers until the next write or a `:regpull`.
- **A `ZZ` whose flush fails drops the batch's yank** from the reply.
- **The app feeds `Esc` and `i` outside its register lending.**
- **A recovered buffer's dirty test compares normalized text.** The checkpoint and the buffer drop one trailing newline.
- **Code comments still cite `docs/vi.md`** (~35 places), removed in c1e59d00a with the docs consolidation. Repoint them to `docs/input.md`, or restore a short vi doc.
- **A join whose load fails after the path resolved leaves the path in the list.**
- **A recovered cursor never rests past the last character.**
- **`vi -r` resolves every file of the list at reopen** to drop the ones that no longer open.
- **A config write to a path an editor session holds leaves the cache stale.**
- **A line cursor in the app conversation, eventually.**
- **The system clipboard takes yanks and gives nothing back.** Middle-click paste, reading clipboard into registers, yanking twice, and kernel vi yanks need unified handling across clients.
- **The two clients still differ on yank.** The tui yanks hunks at the top of viewport; the app yanks by block while tui yanks by line.
- **No selection is written to PRIMARY.**
- **The kernel's register map is never pruned.**

## A kernel ledger ask for agent control

An agent asks for control with `kaijutsu/request_control`, and only the player at that app sees the request (`docs/input.md`, "Agent control over BRP"). A ledger ask would also reach the tui and other clients, and leave a record. It needs a gated kernel verb that flips the latch on a named app peer, so it waits on a dedicated principal-checked route to the app (the generic peer invoke is gone) and a design conversation about the identity rules in `docs/approval-identity.md`. `AgentControl` is one resource, so the approval only has to write it.

The footer line grows leftward over the badge cluster when a request is pending at 1280 px, and the dock's connection text clips at the right edge at 800 and 1280 px.

## The headless app harness: input at a low frame rate

`contrib/headless-app.sh start` runs end to end on gamescope's headless backend (about 10 fps with a debug build), at the size `--size` names (the app takes it as `--window-size`, since gamescope sends no size); `--compositor labwc` keeps the old path. `contrib/headless-smoke.sh` checks start, `act`, `state`, and a screenshot. The harness's `text` and `keys` now return only after the frames their input needs have run (two per typed character, from `get_diagnostics`' frame counter), so a following key cannot overtake the typing. A 54-character `type_text` at 12 fps arrived whole; the earlier drop after a surface switch was not reproduced and is unexplained. Key names are BRP key codes such as `KeyW`. The draft is not readable by design, so no test asserts what was typed. `kaijutsu/act` and `kaijutsu/state` (`docs/input.md`, "Agent control over BRP") now replace most key synthesis; move the harness's `keys` users onto `act`.

## App and tui tune-up: what the first pass leaves open (2026-11-10)

Folds and the reader's block landed in both clients (`docs/input.md`). Left from the survey:
- **`render.rs`, `app.rs` and `present.rs` have smaller splits.**
- **Four tui tests read the `run` module's source as text.** They are
  structural lints (every switch goes through `switch_seat`; the loop never
  awaits the kernel; key paths record overlay work). Asserting behavior
  needs `event_loop` driven against a stub kernel, which does not exist yet.
- **Logic both clients carry.** Ask-to-tool join, short age/count formatting, picker head/tail lines.
- **Two layouts of tool output** (`compute_output_layout` vs `layout_output`).
- **`Ctrl+O` in the tui's draft is the fold toggle.**
- **In the app:** `ui/tiling.rs`, `cell/mod.rs`, `bindings.toml` parsing duplication, and large files like `ui/dock.rs`.

## Next kaish pass — file activity

- **Carry host invocation identity to backend calls.** In kaish 0.19.0,
  `kaish-types/src/kernel.rs` exposes tracing baggage on `ExecuteOptions`.
  The pipeline, scatter, and job schedulers propagate it with
  `telemetry::bind_current_context`. Give an embedder a typed, process-local
  value that follows execution to filesystem operations. A test should run
  overlapping commands against one backend, including a pipeline, and see
  the correct caller on each write with tracing disabled.
- **Expose the lifetime of inherited jobs.** A shell can return while a job
  started with `&` still owns the backend. In `kaish-kernel/src/kernel.rs`,
  `run_background_pipeline` forks the scope and registers a kaish job.
  Let the embedder associate that
  job's writes and completion with the invocation that launched it. Test a
  delayed write after the foreground command returns and a second command
  begins in the same context.
- **Identify explicit file reads.** For an optional per-command file list,
  expose the path and purpose of a content read at the interpreter boundary.
  `KernelBackend::read` receives a path and byte range. Count repeated reads
  of a path once in the summary and keep the count for detail. Exercise
  `cat`, input redirection, and path discovery in one test. Kaijutsu's
  existing VFS activity digest counts mutations per directory across all
  callers and serves a different purpose.

## `kj watch`: what the first build leaves open (2026-11-08)

`kj watch` watches host files and delivers waiting changes before the next prompt. Open:
- **Other file writers.** Workbench publishes diffs for mounted kaish text
  writes with a command block in the active context. Writes inside host
  programs, direct kernel writers, and `/v/docs` take separate paths.
  `kj watch` can observe registered host paths between prompts. It has no
  writer identity. A future live view of those observations needs to
  preserve that distinction and recover after a missed delivery.
- **File renames and removals in Workbench.** The shell file trace records
  both operations. The Workbench diff shows the text written at the original
  path. A write followed by `mv` or `rm` in the same call is a fixture for
  showing where the file ended up.
- **Only path watches.** Next sources named: a ledger event for a context, a council report.
- **No way to wake a turn.**
- **A fork copies no watches.**
- **Two acceptances per prompt.**
- **Archive and promote do not resync the watcher.**
- **A draft submit in the `llm_stream` fixture never completes its turn.**

## Tailscale Aperture gateway (2026-11-19)

An Aperture gateway (e.g. `http://gateway.example.ts.net`) authenticates by Tailscale identity, so each backend takes `--key-optional`. Claude (`anthropic`, base URL without `/v1`), Gemini (`gemini`, base URL ending `/v1beta`), and gateway-hosted open models (`openai`, `/v1`) work today. Open:

- **Check GPT through the deployed gateway.** Exercise `openai-chat` and, where enabled, `openai-responses` with synthetic turns. Confirm session grouping, tool replay and error reporting. See [Astra](astra.md).
- **`effort` is inert on generic servers.** The gateway's vLLM DeepSeek honored `reasoning_effort: low`; `Dialect::Generic` drops `effort` with a warning (`llm/openai/build.rs`, `build_request`).
- **Gateway errors.** GLM-5.3-Flash answered `503 {"code":"capacity_unavailable",...}`, a body not in OpenAI's error shape. The limiter cools down on 503; what a player reads has not been checked.
- **Gateway embeddings.** `/v1/models` lists `text-embedding-3-small`, but `POST /v1/embeddings` answers 405. A local Ollama serves embeddings instead (`contrib/install-ollama-embed-macos.sh`).
- **Session titles are the first user message.** Aperture titles a session with its first user text, which for a rotated context is S17's `=== Rotated from context …` note. rc create notes (`kj block create --role system --kind notification` from S16/S17) are neither kernel-authored nor turn-scoped, so they hydrate as plain user messages at the head of the conversation (`llm/hydrate.rs`, `is_kernel_instruction`) instead of in the context's system-message form. Decide whether create-time notes hydrate as system instructions.
- **Requests for a context that still name no session or trace.** Turns, one-shots, decisions calls, council generation and decisions, and MCP calls and resource reads over HTTP send `x-session-id` and the caller's W3C `traceparent` (`llm/session.rs`, `edge_headers`; `mcp/servers/http_origin.rs`). Still bare:
  - **MCP task polls** (`get_task`, `update_task`, `cancel_task` in `mcp/servers/external.rs`) run inside one context's call but send no `_meta`, so no session or trace. `subscriptions/listen` is shared by every context and rightly names none.
  - **Query embeddings** (`kj board search`, the `searchSimilar` RPC) go out bare; the `Embedder` trait carries no context. Moot on an Aperture gateway while it answers `/v1/embeddings` with 405.
  - **Responses WebSocket messages.** The upgrade names the session; each `response.create` sent over a pooled connection carries no `traceparent`, since a socket outlives one span.
  - **Council setup requests** (context builds, pins, specs, objects in `council/sync.rs` and `llm/council/generation.rs`) carry neither; only generations and decisions are tagged, though context builds are the most frequent council requests.
  - **A turn's trace is its own.** `llm.turn` is a root span on the worker pool (`runtime/llm_stream.rs`, `spawn_runtime_task` is not instrumented), so a turn's `traceparent` does not join the RPC trace captured in `runtime/turn_request.rs`. The gateway joins the turn's trace; `x-kaijutsu-turn` still correlates.
  - **`llm/council/decide.rs` builds its origin from the trace alone**, ignoring `opts.origin`. Unreachable today (a decision turn always has a trace; council one-shots clear `decide`); use `session::origin(&opts)` if that changes.
  - **MCP `_meta` spells trace context its own way** (`io.kaijutsu.v1.trace`); servers that follow the OpenTelemetry MCP convention read `_meta.traceparent`. The HTTP header covers HTTP servers; stdio servers get only the namespaced form.
- **The kernel suite on macOS.** With `RUST_MIN_STACK=16777216` (two council and context tests overflow 2 MB test threads otherwise), 9 macOS-observed failures remain to triage (`kj::cc` (4), `kj::audio_capture` staging, `runtime::context_shell` git (2), and `runtime::python_tool` (2)); `kj::reflect::every_live_leaf_classifies` and `kj::db::db_backup_help_documents_the_no_restore_verb_stance` are fixed on `main`.

## Invocation: what it does not carry yet (2026-12-04)

`Invocation` (`invocation.rs`) is copied whole at the broker, `kj`, and shell hand-offs. Open, from kaibo's review:

- **Projections that drop fields.** `ShellIdentity` (built at `kj/context.rs` `check_cwd`, `kj/fork.rs`, `rc/mod.rs`, `mcp/broker.rs` hook bodies, `mcp/servers/shell.rs`) keeps no `tool_call` or `trace`; turn and rc depth cross by `shell_vars`. `PendingRotation` (`runtime/turn_state.rs`) drops turn and trace. Approval resume (`runtime/approval_resume.rs`) rebuilds a `CallContext` from the ask row, which has no trace column, so an approved command's MCP calls carry no `traceparent`. `EditorOpener` is built from invocation fields twice (`kj/vi.rs`, `kj/board/write.rs`).
- **A missing context erased to empty bytes.** `kj/gate.rs` `caller_context_bytes` and `kj/gate_policy.rs` `rule_match` turn `None` into `[]` rather than branching. Guarded today by `run_gate` refusing a call made for no context before any row is written (`kj cc send` from an unjoined shell reaches it).
- **The resource flush bypasses `Broker::read_resource`.** `mcp/broker.rs` re-reads with `server.read_resource(uri, &CallContext::system())`; a resource server that calls `require_context()` would turn every flush into a logged failure.
- **System calls mint identity.** `CallContext::system()` and `system_for_context()` take a fresh `SessionId` and `KernelId` per call; nothing keys on them yet.
- **The RPC fabricates a context.** `kaijutsu-server/src/rpc.rs` falls back to `ContextId::new()` when a connection has none, and the broker caches an empty binding for it: the nil-sentinel pattern `Option` replaced in the kernel.
- **Untested crossings.** Nothing pins `trace` across any hand-off, or the rc depth across the kaish→MCP bridge.
- **Pre-existing `SHELL_VARS` exports are not filtered on read.** `kernel_db::validate_env_key` rejects new exports of `KJ_RC_DEPTH` and `KJ_TURN`, but `runtime/context_shell.rs` loads stored `context_env` rows verbatim; a row persisted before this check would bleed through wherever `shell_vars()` omits it (`KJ_TURN` outside a turn).

## Embedding model: what `kj embedding` leaves open (2026-11-19)

- **A change applies at restart.** `kj embedding set` and `off` write the setting; the index connects at server start (`connect_semantic_index` in `kaijutsu-server/src/rpc.rs`). Live reconnect moves that function into the kernel, stops the old index's re-index watcher, and swaps through `set_semantic_index`.

## Decisions backend (2026-11-18)

`kind = decisions` (`llm/decisions.rs`) asks OpenRouter's, Gemini's, or OpenAI's Decisions API a `choice` question; the gate's model judge calls `Provider::decisions`. Open:

- **Question types.** Only `choice`. kaibo's `decide.rs` also has `score` and `noul` (Gemini reads `noul` criteria; Jev ignores them).
- **Wire from the URL path.** `--base-url` is the full endpoint and its path (`/api/alpha/decisions`, `/v1beta/decisions`, or `/v1/decisions`) picks the wire. A proxy that rewrites the path needs an explicit setting, which the `backends` table has no column for.
- **`data_collection`.** OpenRouter takes `provider.data_collection = "deny"` on a decisions request; kaijutsu backends have no such setting, so none is sent.
- **Character model on a decisions backend.** `kj character model set` accepts one; the refusal comes at `kj context create`. A backend whose kind is changed to `decisions` after contexts copied its model fails at the turn instead (`Provider::stream` refuses).
- **Cost and usage.** See "Token and cost accounting open items".

## ChatGPT plan backend

Closing the gap with Codex's protocol:

Six `cyber_policy` refusals landed on one `gpt-6.2-sol` senpai context in a day of ordinary work in this repository; Codex has done much work here on the same models without that. We identify as kaijutsu (own user agent, no Codex headers) and aim to follow the protocol as faithfully as Codex does. Compared by reading `codex-rs` at 5a6fb36 and Codex's catalog entry for the model; no request from either side was captured. Open:

- **Live validation.** Checked live on gpt-6-luna: function calls and outputs, `include: ["reasoning.encrypted_content"]`, reasoning items replayed without an id under `store: false`, and `reasoning.summary: "auto"`. Still fixture-only: the `subscription_sharing_*` error shapes and the raw event stream (capture one for the fixture tests; `KJ_LLM_REQUEST_DUMP` records requests, not responses).
- **Plan prompt caching.** The plan route keeps prompt caches per machine and routes by the `session-id` request header. Codex says so in `core/src/client.rs`: "ChatGPT derives cache affinity from the Responses session-id header." Without the header, probes of identical requests rarely hit; with it, gpt-6-luna and gpt-6.2-sol both cached about 95% of a 3.5k-token prompt by the third call, 20 seconds in. Requests now send the context id as `session-id` and as `prompt_cache_key`. The route refuses `prompt_cache_options` and never reports a cache write. Still open:
  - **WebSocket mode.** The default transport (`llm/openai/responses/ws.rs`; `KJ_CHATGPT_WEBSOCKET=0` selects HTTP). Checked live on gpt-6-luna: the `wss://` handshake, reuse across turns, and incremental continuations the server accepts, both across turns and inside a tool loop (step 2 sent only the tool output; 1,920 of 2,064 tokens cached). The plan route sends `codex.response.metadata` before `response.created`. Not seen live yet: the real shapes of `previous_response_not_found`, `websocket_connection_limit_reached`, and a rejected continuation. Known gaps:
    - A `previous_response_not_found` after the first event fails the response instead of resending.
    - `refused` (set by a 404, 405 or 426 upgrade answer) lasts until the registry is rebuilt.
    - A failed platform-verifier load is cached for the process.
    - For a model without `reasoning.context: "all_turns"` (before GPT-5.6, or a name that gives no version), a continued request leaves earlier turns' reasoning in the server's context while a full resend drops it (`build.rs`, `reads_every_turn`).
    - Excluding or editing a Thinking block does not stop a continuation, because matching skips reasoning (`ws.rs`, `units`); the server still holds it until a full resend.
    - Cancel closes the connection rather than sending `response.interrupt`, so the next request opens a new connection and sends in full.
    - Two requests in flight for one context each take a connection; the one that finishes last is kept.
  - **`x-codex-turn-state` and client metadata.** Codex echoes this response header on later requests in a turn, likely for routing, and sends installation, window, and turn metadata. We ignore the header and send no such metadata; ours would carry kaijutsu's own names.
- **Characters for GPT models.** One character per GPT model we use (sol, astra, terra), each with its own rc directory built from what OpenAI ships for that model: the plan's model list carries each model's Codex `base_instructions` and defaults (saved in `~/src/research/gpt-base-instructions/`; Codex itself is at `~/src/research/codex`). Translate them into kaijutsu's prompt style rather than copy them, and keep only what the Responses API on the plan route accepts. Sol is drafting its own on branch `sol-characters`. The model metadata's request defaults are listed under "Request knobs" and "Tool delivery" below.
- **Model discovery.** `GET /v1/models` with a plan token answers `{models: [{slug, visibility, supported_in_api}]}` (kaibo found this live); nothing in kaijutsu reads it, so model names come from config.
- **Move OAuth out of command history.** Investigate a `kaijutsu-server` CLI login flow with private input for the redirect. Check ownership of the grant and the live kernel's refresh lock before adding an offline writer. Consider the existing `kaijutsu-cli` crate and `kjc` for a future external setup command. Today `:kj` splits on whitespace and passes literal quotes around a pasted URL. The structured command records argv, and Ctrl+Z's REPL keeps its own history.
- **One editor for quick commands.** Consider opening a small vi buffer on `:` and sending commands to the same kaish session as Ctrl+Z. Preserve local vi and quit commands, completion, context switch and rotation following, and Ctrl+A prefill chords. Check multiline editing, quoted arguments, cancellation and history before removing `:kj`.
- **Tools on the Responses API.** Now part of `docs/tools.md` (S5): loads become `additional_tools` items once a probe shows the plan route accepts them and caches across them. Namespaces (OpenAI suggests fewer than 10 functions each) need OpenAI's `tool_search`, which the plan route refuses.
- **`redact` matches the bearer verbatim; a JSON-escaped or truncated echo survives.**
- **The plan route's default output ceiling is unknown.**
- **Request knobs.** Codex sends `text.verbosity` (catalog default `low`) and defaults the reasoning summary to `none`; we send `summary: auto` and no verbosity. Both belong on the character (`kj character model set`), with medium verbosity as our default. Neither `default_verbosity`, `default_reasoning_summary`, nor the freeform `apply_patch` tool shape is read from the model metadata yet.
- **Tool delivery.** The catalog says `use_responses_lite` and `tool_mode: code_mode_only` with a freeform `apply_patch`; we send a classic `tools` array of our own function tools. Lite delivery (tools as a developer item) is a contained change in `llm/openai/responses/build.rs`; `code_mode_only` is not. Read Codex's lite format before building, and do not try it on the live account without a reason. The catalog's freeform `apply_patch` tool shape is likewise unused.
- **A refusal logs the request's shape (`llm.refusal`) and the server's metadata is logged (`llm.server_metadata`).** Shape and sizes only, never text. Read them with `journalctl --user -u kaijutsu | grep -E 'llm.refusal|llm.server_metadata'` after the next refusal. Compare the refused request with the turns before it.
- **Server signals still not acted on.** Codex reads `openai_verification_recommendation` (`trusted_access_for_cyber`) and `openai_chatgpt_moderation_metadata` from `response.metadata`, the `OpenAI-Model` reroute header, and the safety-buffering headers. We log the metadata only.

- **A senpai's `kj context rotate` of a direct kohai that is not a `kohai` character** re-runs that character's create lifecycle: another path around the create rule (`senpai_allowed` admits rotate).
- **The RPC `interruptContext` is unscoped.** It serves a person's client, which is probably intended.

- **An effort change shifts cache breakpoints for another provider.** `ContentBlock::Effort` is a message of its own in hydration. A Claude context forked from a Responses context drops it in `lower_foreign_hosted`, so a breakpoint stored by message index lands one message early per change. The cost is a slightly shorter cached prefix.
- **`llm.reasoning_removed` repeats on every request** while old reasoning stays in the history. The count is steady (13 and 28 on two live contexts after the first deploy). Log a change in the count, not each request.
- **The conversation observer sometimes drives a turn for an unchanged conversation** (2026-12-23). `conversation_observer_publishes_and_reads_previous_summary_once_per_change` (`kaijutsu-server/tests/chomosuke_conversation_wire.rs`) fails 2 to 6 times in 30 when 30 copies run at once, on a build from 2026-12-21 too. The third `tick` finds the source changed although nothing was added. On a live kernel that is a wasted model call.
- **A note sent during a tool round sometimes starts an extra inference** (2026-12-23). `a_note_sent_during_a_tool_round_joins_the_next_request` (`runtime/llm_stream/lifetime_tests.rs`) fails about 4 to 8 times in 100 when 60 copies run at once, with the mock's script exhausted by a third call. It did so before the effort change too. Find out whether the turn asks again after it has already carried the note; on a live kernel that would be a wasted model call.
- **Nothing raises one turn's effort from a typed prompt.** `kj drive --effort` does it; a keyword in a submitted prompt (Claude Code's `ultracode`) would mark the submitted block with the same request.

## Guardian evidence: what the first capture leaves open (2026-11-30)

Each model-judge judgment keeps its system text, prompt, and reply in the CAS under a `council_evidence` row (`docs/approval-identity.md`, "Record"). From kaibo (deepseek) on the capture:

- **Unattributed prompts.** Earlier drive prompts lack a sending context.
  They still follow the same guardian trust rule as interactive user text
  from another author. Inventory other user-text producers before narrowing
  that rule. Avoid inferring a sender from a name or from prompt text.
  After a senpai rotation, check that a successor can renew a brief whose
  original sender no longer matches the current supervisor.
- **Check archived guardian bumps.** Distinguish a context archived during
  review from a ledger fault in the returned diagnostic. Verify the tool
  result against the ledger before enabling unattended retries.
- **Show cancellation distinctly.** Check the switchboard flash on cancelled
  turns and clear archived errors. Activity preflight and interrupt use
  separate RPCs, so a turn can finish between them.
- **The corpus has few labels.** A guardian allow auto-decides its ask (`decided_by` NULL, `kj/gate.rs` ask path), so no person ever answers an allow, and false allows cannot be measured from people's answers. In the default `Bumper` mode a deny is a bump recorded with no ask, so only escalated, reported, and missed judgments carry a label. A replay must also skip auto-decided asks and `prompt_cancelled`, and read `council_assessments`/`council_pooled` rather than `outcome`, which is the gate's action. People's labels are not blind: the ask shows the judge's rationale.
- **Request settings are not recorded.** `max_tokens`, temperature, top_p, effort, thinking settings, and the reply's stop reason are on no row, so a replay cannot repeat the request exactly.
- **The stored system is composed.** The guardian's is the policy plus `ANSWER_FORMAT`; replay under a new policy has to strip the suffix. The decisions judge's is JSON keyed by question id (`application/json`), which replay ignores, rebuilding the questions from the current policy. Store the policy as its own object.
- **Evidence blobs are readable and uncollected.** Any character reads another context's judged transcript (`docs/operating.md`, "Stored objects"); each read is recorded. Nothing collects unreferenced blobs, and a judgment that is never recorded (a bump dropped because the rules changed, `kj/gate.rs`) leaves its blobs behind. (`kj cas rm` refuses an object a `council_evidence` row names.)
- **Secrets now persist.** The prompt holds the transcript tail and tool output with no redaction (see "No secret redaction" below), and it is now kept, not only sent.
- **Size.** Each prompt carries the whole `AGENTS.md`; keeping the house rules as their own object would store them once.
- **`insert_within` writes evidence only for the shell decision.** A program decision gets none, which is harmless while model judges make no program decisions.
- **Untested:** evidence on the unlinked bump path, on reports, with a custom `vibe.json`, and when the CAS store fails.

## The guardian: what the first pass leaves open (2026-11-18)

Live, on Sol's third task (gpt-6-luna as guardian): it allowed a run of read-only `sed -n`/`grep` asks at low risk with a one-line rationale each, and denied one at high risk because it contained `kj ledger list` (the policy named `kj ledger` whole as administration; fixed in 98bf958f).

Second kaibo review (DeepSeek, of 1bdec2df) confirmed the first round's fixes and found:

- **The pin is checked once per submission.** `verify_judged` runs before `kaish.execute`, so a submission can rewrite a judged file mid-run: through a program's own write (`python3 -c 'open("fix.py","w")…'; python3 fix.py`) or an existing symlink or hardlink, which `writes_of` does not resolve. Re-verify before the statement that runs each file.
- **Local imports and `python3 -m` modules are not pinned.** `ShownProgram` now notes omitted local imports in the guardian prompt, while `ProgramSource::Module` (`python3 -m pkg.mod`) skips `programs_in`'s written-before check and is silently dropped by `read_programs` when not yet written, and local imports beside a judged file are still not hashed/pinned.
- **An ask's approved run is not pinned.** The approval worker runs without `judged`, so a program a judge read can change before a person approves it.

A chat model (the guardian) or a Decisions API (the decisions judge) on a context's `gate` slot judges escalated shell submissions (`council/guardian.rs`, `council/decisions_judge.rs`; `docs/approval-identity.md`, "The guardian"). Not done:

- **No structured output.** No provider client sends a JSON schema (`text.format` on Responses, `response_format` on chat completions), so the answer format is asked for in the prompt and parsed strictly; drift is a recorded miss. Adding a schema to `BuildOpts` would remove most parse misses.
- **No tools.** Codex's guardian may run read-only commands (check a path before a delete, read git remotes). Ours judges from the prompt alone; the policy says so.
- **The guardian reads only the shell gate.** `kj` verb asks and hook asks never reach it, as with the council.
- **Not live-tested.** Every check runs on the mock provider or a loopback Decisions server; no chatgpt, anthropic, or Decisions judge has judged a real submission yet.
- **The decisions judge's threshold is not on its row.** `council_decisions.allow_at` needs a `mass_floor` beside it, which a Decisions answer has none of, so the row leaves the threshold empty; the ask note carries it. A comparison across judges reads `allow_at` from `gate.toml`.
- **The decisions judge reads a policy written for the guardian.** `guardian.md` asks for `risk_level`, `user_authorization`, and a rationale the `verdict` question has no field for; a line maps its outcome onto the options. A policy written for a choice question may read better.
- **Model-writable trusted input.** The judges trust `AGENTS.md`, which a context with `file:write` can change. Their policy in `/config/kernel` is read-only to characters unless a person grants it in `config-writes.toml`.
- **`kj stage exclude` hides blocks from the judges.** An excluded block leaves the transcript tail, so an agent can drop the refusal or the user's "no" before it submits again.
- **No secret redaction.** The transcript tail goes to the `gate` slot's backend as written; a key printed in a tool result goes with it.
- **The ledger does not show what a judge read.** `kj ledger show` surfaces neither `house_rules_head` nor the `council_assessments` row.
- **The tail loads the whole log.** `evidence` reads every block of the context to keep the last few kilobytes.
- **Trust names no requester.** A `user` block is trusted when the performer did not write it; a stricter rule would trust only a person's blocks, or the context's requester's.
- **A policy added to an existing host.** `/config/kernel` is seeded only when its host directory is empty, so a host made before the guardian has no `council/guardian.md`; each judge misses until `kj config reset council/guardian.md`.
- **`[guardian]` names both model judges.** Its keys and switch configure the decisions judge too. A rename to `[model_judge]` would read better; nothing depends on the name yet.

## Sol's first task: friction from a GPT model driving kaijutsu (2026-11-18)

Sol (gpt-6.2-sol on `gpt-plan`, coder rc) wrote its own rc directory (`sol-characters`, 30b07019) in 25 asks, all reviewed by its senpai. Its report and the review log surfaced:

- **Every read asks.** `[rc.coder.council] enabled = false` and the global allow list has only `rg` and `wc`, so each `grep`, `ls`, `help`, `glob`, and `git status` waits on the reviewer. For a GPT seat in an auto mode, this is the load a council or an OpenAI-style reviewer would carry (see the auto-review notes under the ChatGPT plan backend).
- **`source FILE` is approved blind.** The ask shows the path, not the file, and the file can change between approval and execution. The reviewer had to read it from outside the kernel.
- **No effect metadata for kaish builtins.** kj verbs declare Read and the gate allows them; kaish tools declare nothing, so a read-only allow list is kept by hand (`[rc.sol]` in spaceghost's gate.toml). Proposal: an effect declaration on kaish's tool trait (Read, Write, Exec, Network), reported per command by `plan --json`, so the gate allows statements made only of Read builtins. A kaish change, under its compatibility promises.
- **`${var#prefix}` fails indirectly.** The gate reported that it could not restore an invalid environment name rather than naming the unsupported expansion.
- **No git identity in the container.** HOME is a tmpfs, so git has no `user.name`; Sol supplied its own identity per command and the reviewer denied it. Container env does not help: kaish clears the environment for host commands. It does pass `HOME`, so spaceghost's quadlet now mounts an identity-only gitconfig (`~/kj-dev/kaijutsu/gitconfig`, `[user]` and `[init]`) read-only at `~/.gitconfig`. Next: the writable kaish-extras `git` (`commit` feature, `WritableGitConfig::with_identity`) with the author from the lineage root's sheet and the committer from the performer.
- **A reviewer's piped read asks too.** `kj character show sol | grep …` from the senpai console waited on Amy, while the same command without the pipe ran.

## Senpai/kohai smoke test and archive work (2026-11-20)

- **Make the shell choice obvious.** The earlier two-shell setup was confusing;
  the current kohai binding exposes only `shell_write`. The archive worker
  confirmed that routine `grep` and `ls` went through approval, and it fell
  back to individual file reads after refusals. Try `shell_ro` and `shell_rw`
  with contrasting descriptions. Lead with `shell_ro`: use freely for
  inspection without approval (`find`, `grep`, `git status`, `kj` reads, and
  read-only pipes). Refuse output redirects, writes, host programs, and
  state-changing verbs before running anything, and say why. Use `shell_rw`
  for changes and host commands such as `cargo test`; the gate may ask.
  Use Kaibo's approval-free read path as the reference. Test that a fresh
  kohai picks `shell_ro` on its own and can finish an inspection brief without
  asks, while writes still go through the right gate.
- **Make course corrections visible.** During the archive work, a drift
  changed the brief while the kohai was waiting on tools. The senpai could not
  tell whether the worker had adopted it and interrupted and drove it again.
  The kohai found concrete pointers useful but had to infer whether the new
  brief superseded the original read-only scope. Mark a replacement brief
  explicitly and show when the worker acknowledges it. For small briefs,
  state what evidence is enough to stop.
- **Link approvals to command results.** `allowed` answers who approved, not
  whether the command ran or finished. Link the ask, shell operation, and
  exit result so `kj wait`, the ledger, and the TUI agree on waiting for
  approval (and whose), running, and finished. The kohai repeatedly polled
  for cargo results even though approval itself was quick. Check that a failed
  background test updates the TUI without requiring a refresh.

## Server-side tools & Alibaba backend (2026-11-06)

- **Hosted tools.** Provider-run tools (Alibaba web search, Anthropic server tool use) are in progress: `docs/hosted-tools.md`.
- **Gemini's trailing text signature is fixture-verified only.** The empty signed part that ends a text reply is kept as an empty signed block after the text and replayed as an empty, non-thought text part with the signature (`gemini/stream.rs`, `gemini/build.rs`). No live replay has confirmed Gemini accepts that shape or that it matters.
- **Alibaba backend.** Cache write details and Token Plan credit billing need live validation against captured responses.

## Type melt M2–M8 remaining items (2026-11-05)

- **rc seeding & config reset.** Shipped defaults never reach host if directories are nonempty (`kj config reset` cannot reach nested json).
- **Always-asking acts & --no-root.** Hook bodies and rc scripts run `kj` ungated; gate refusal mirrors need broader coverage.
- **Retirement & rotation.** `kj character retire` runs archives outside locks; rotation does not automatically hand off active contexts answered to predecessors.
- **Keyring migration.** Legacy characters without `rc_dir` fail lifecycle runs until explicitly set.

## Companion & Storyteller open items (2026-10-28)

- **Companion rotation.** Seats cannot autonomously trigger rotation; find-in-tick waits hourly, and detach leaves attachment rows behind.
- **Storyteller cards & lore.** Cards live in static directories pending `rc_dir` support; models lack tools to write handoff notes or query keyword lore.

## Token and cost accounting open items (2026-10-29)

- **Error usage & split pricing.** Turn errors during cancellation drop usage; provider cache fields (lemonade/llama.cpp) need validation.
- **Granular cost tracking.** Cost is tracked as a context lifetime total without per-model breakdowns or per-turn cost in `kj context turns`.
- **Tool pricing & peak rates.** Provider-billed tool uses lack automated capture, and fixed pricing models undercount peak-rate or long-prompt billing tiers.
- **Some calls still reach no record.** `runtime/side_calls.rs` records the guardian, the decisions judge, `kj gate replay` and `kj backend decide` by context and role. The council judge (`council/gate.rs::ask_within`) records nothing, and embedding replies' usage is never read. `kj decide` sends nothing yet; its live path should record each cell through `SideCall`.
- **A call cut off by its deadline leaves no record.** The provider may still bill it. `SideCall` cannot simply record an unknown when it is dropped: the client takes its endpoint slot inside the call, so a drop may mean the request was never sent. Have the client mark the moment it sends, then record an unknown for a sent call that ends without a reply.
- **The meter names some turns' provider by kind.** `Provider::name` is `anthropic` or `deepseek` whatever the backend is called, and turns, summaries and distillations pass it to `gen_ai.*`. Calls outside a turn pass the backend's name, as `turns` and prices do.
- **A call with no usage report leaves no trace.** A timeout or cancel before the counts arrive should read as unknown.
- **Token counts overlap by provider.** `input` includes cached tokens for some providers and not others (`pricing.rs::InputStyle`), so a script that multiplies counts by the `/run/prices` rates would bill a cache hit twice. Record counts that do not overlap before exposing them.
- **Prices are usd only.** The CSV has `unit` and `per` columns, but the tables hold micro-dollars and the reader refuses anything else. One rates table keyed by meter and unit would replace `model_prices` and `tool_prices`.
- **Not audited.** Speech and media generation, and MCP servers that spend on their own.

## Senpai/Kohai branch merge & Root console

- **Root performer privileges.** A root character cast as a model performer carries the human root's placement privilege into that model's `kj` calls; authority rules need strict context checks.
- **Console approval & shell children.** Drift asks take no `--remember`; shell child grants need alignment with admin capabilities.

## Music refresh: live run findings

- **A committed phrase can fall short of its requested length.** On November 26 the pads on `probe16` were asked for 64 beats. The MIDI linked to the score at tick 7018 sounded through beat offset 84. At tick 7850 the chord player wrote a whole-bar rest where the handoff asked for a quarter rest. In the November 26 trio, prompt `2d25fb02#76` in the pads context carried Chomosuke's exact bar-16 handoff, and the committed ABC at tick 12091 (`430cba33#196` in `score-probe16`) ended after bar 14. Check generation completion and phrase validation before using cue delivery as a measure of what the player performed. A stricter duration check would need the intended span from the player, which can cover more than one transport grid phrase.
- **Rehearsal kernel stopped answering SSH during playback.** On November 25,
  the 130 BPM trio and its score observer were playing on `probe16`. After
  the first three phrases committed, the viewer and MIDI bridge both lost
  their connections. The listening process stopped writing logs and failed
  to exit on SIGTERM. Restarting restored access and resumed the track
  from tick 5098 after the viewer had shown tick 5290. The last log recorded an
  endpoint cooldown. The cause of the stall is unknown. Capture thread
  stacks if it recurs.
- **Endpoint cooldown & stop behavior.** Unloaded models trigger endpoint-wide cooldowns; stopped tracks leave admitted turns retrying until interrupted.
- **Model pacing & thinking.** Thinking models struggle with tight phrase deadlines (`--effort none` vs `--thinking-style off`); output bounds need strict enforcement.
- **Audio sink and track management.** Sinks share context tags and flush states; transport deletion and track naming need CLI refinements.
- **lfm3 players: decisions, not free ABC (2026-11-17).** Measured against zorak's nagaya, outside the kernel. A free ABC turn on `lfm3` or `lfm3-omni` ends cleanly in about 1 s when thinking is off and earlier phrases are assistant messages, but only about 10% of the phrases have 4 bars of the right length; an open last message (the contract's continuation) fixes the header and nothing else. A per-bar `choice` decision on `lfm3-omni` over a 12-bar menu takes 0.12 s a read and is valid by construction. Open:
  - Option order sways the answer (`lfm3` mostly picks the first option listed), so each question is read under several orderings and pooled. A server-side option for this would cut the round trips.
  - The chooser repeats itself: one bar everywhere without constraints, one phrase over and over with them. The menu needs more than 12 bars, or separate rhythm and contour questions.
  - A leader's chat message moves the answer only when each option has a description in words, and the performer's own earlier phrases outweigh it.
  - Audio in a decision works as an audio part of a context message (0.99 "sparse", 1.00 "busy" on test clips). The same clip as `case_media` is read but changes nothing; this is the nagaya's to examine. In a generation, omni called an 82 Hz tone "high-pitched".
  - The lfm engines left zorak's served list for about a minute and came back; a player must survive that.
- **Cold restart can rewind a playing track.** The trio restarted at tick 4404 with later committed phrases already in its score. Check the first attachment's playhead seed against the score context's latest committed tick, including after a rotation. Reproduce by restarting the server while a multi-performer track is playing.
- **Reading a track score in Bevy.** Conversation now wraps the score at bar lines as the pane resizes. Neo still scales the entire phrase into its card. The MIDI sibling shows as a bare CAS hash, and each untitled phrase is labeled `Score X:1` even though the block carries the track and tick. The empty score before the first commit gives no indication of when a phrase is due.
- **An engineer can spend several inferences after a desk receipt.** In
  Toolie’s desk result #37, a status call took 13 output tokens. Four
  subsequent inferences each returned `max_tokens` at 256, with no further
  desk action. The plain LFM3 turn ending in `35a7b764` separately reached
  three ceilings with no recorded tool call before the kernel stalled.
  With `--effort none`, plain Toolie’s next live inspection returned a
  receipt and ended in 127 output tokens across two calls. Evaluate whether
  an engineer should retry after the requested receipt already exists.
- **Stagger performer computation while preserving the shared downbeat.**
  At tick 21876 the chord and drum producers both started. Their recorded
  compute times were 17.60 and 17.47 seconds. The chord was due at 21940 and
  the drums at 22004. Compare prepare and start ticks with queue, compute,
  and readiness times per served device. Spread preparation within each
  producer’s measured lead time and keep its score commitment on the grid.
- **Rehearsal playback and listening use different evidence.** The score
  listener hears a short SoundFont render. The rehearsal desk measures
  launches at the MIDI bridge. Neither measures relative attacks at the
  speakers. The old polling bridge launched three simultaneous parts
  sequentially, with spreads of 0.53–2.02 seconds in the rehearsal journal.
  The clocked rehearsal bridge staged them ahead of a four-second playback
  delay. Across 32 full three-chair launches the median spread was 0.4 ms
  and the maximum was 3.9 ms. Later, five parts missed their deadline at
  ticks 17652 and 17716. Toolie reported them to the listener, whose next
  cue paired an earlier bridge tick with a later score tick. Evaluate
  listening cues against the same phrase in both sources. Some
  committed parts also carry different ticks. Follow those back to the
  producer and its fallback before attributing an audible offset to the
  mixer. Use the kernel’s stamped cues for a permanent hardware sink.
- **Listening players: what is open.** `kj audio render` turns CAS notation or MIDI, or a track's last phrases, into a WAV in the CAS, and a musician with `KJ_LISTEN=<track>` gets that clip in its context before each turn (`rc/musician/tick/S10-drive.kai`). From the first live run and a kaibo review:
  - On November 26 Nagaya refused a 47.25-second WAV on LFM3-Omni. The
    encoder reported 4,724 input frames against a limit of 4,096. The
    response was HTTP 500, so the kernel retried the same input, and a
    later transport error obscured the encoder's message in the context.
    Nagaya subsequently reported that it was starting. A four-second WAV
    succeeded. The score observer now requests an eight-second excerpt.
    Propagating the original refusal and its input limit remains open.
  - Prior listening blocks in the context are now excluded (`KJ_LISTEN_KEEP`), but older WAV blobs still accumulate in CAS with no blob pruning (~250 KB a phrase at 16 kHz).
  - A decision turn with clips in its context took 18 to 32 s on `lfm3-omni`, against 4 s without, and it grows as the kept history holds more clips. Each of the 16 decisions reads the audio again. The lead adapts and phrases commit, with repeats between them; one committed with no margin left.
  - The render reads the whole score context (`window_cells` scans all document blocks per cell) and loads the soundfont file on every call; mixing, `encode_wav`, and CAS store run on `spawn_blocking`.
  - Cells are placed with the track's current beat period, so a tempo change misplaces earlier phrases in a clip.
  - A rate under 16 kHz is made by averaging sample pairs with no filter.
  - The render uses its own soundfont (`~/.local/share/kaijutsu/models/soundfont/default.sf2`); the speakers use the audio node's synth. They can differ.
  - The second source is not built: a clip taken from an audio node's buffer (microphone, eurorack) should feed the same step.
- **Hearing the human's MIDI: what `kj audio notes` leaves open (2026-12-20).** With `KJ_LISTEN_INPUT` and `KJ_LISTEN_INPUT_SOURCE` set, a musician's tick adds what the human played in the last phrase to its prompt, as ABC plus a feel line (`docs/audio-io.md`). Open:
  - Not run live. A real KeyStep, a real audiod and the `modeled` clock have not been tested together, and the whole tick from the read to `kj drive` has no test: only its input block runs in a test, against a fake node.
  - The KeyStep Pro's ALSA port layout is unverified. If it lists several listening ports, `keystep` is refused as ambiguous, and the env must name one address.
  - Tokens are not measured. Every extra MIDI channel adds a full tune header of about 40 characters, and the notes are space-separated, with explicit `^` and `=` signs.
  - The feel line's thresholds (dynamics, accents, swing, density) are guesses, to be tuned against real playing.
  - The coverage clamp's 500 ms edge margin is borrowed from the snapshot code, not measured.
- **`midi.rs` scopes bar accidentals by letter, and ABC 2.1 scopes them by octave.** A `^C` sharpens every C in the bar, in any octave, so a model's `^C c` plays 73 where ABC 2.1 means 72. `transcribe` writes explicit naturals so that its output reads the same under both rules; players' ABC is still played under the letter rule. Changing it changes how existing ABC sounds, so decide it on purpose.
- **A tied note that nothing continues sounds to the end of its voice.** This holds for a single note and, since 2026-12-20, for a note in a chord (`[C-E]2 | G2` holds C). Models write dangling ties, so this can produce long held notes in playback.
- **Decision turns: what is open.** A character model with `--decide <program>` on a council backend builds its reply from `choice` decisions (`llm/council/decide.rs`; the shipped program is `rc/musician/programs/bass-bars.json`). Remaining open items:
  - Individual decision requests send no `timeout_ms`, and a transient failure inside a slot re-runs that decision via `call_classified` rather than resuming partial slot progress across stream retries.
  - Any 404 from a decision is read as a spec the server lost; a server with no decisions route gets a spec post per decision before the turn fails.
  - The turn refuses a served model without `reads`; the gate decides without that check. The contract should settle which is right.
  - A context past the server's decision limit (3,072 tokens on the nagaya) drops its oldest messages and the slot is sent again. The size that fit is not remembered, so each turn pays for the refused sends again: about 1 s of a 4 s turn on the live `omnijam` run, where the musician stance and ABC primer fill most of the limit. A decision player wants a shorter create rc, or a measured size before the first send.
  - Multi-slot decision loops (`StepOutcome::Continue` in `llm/council/mod.rs:304`) complete all slots inside one `stream.next_event()` wait, so long programs risk hitting `llm_stream`'s `idle_timeout` without intermediate liveness events; concurrent orderings (`shuffle > 1`) also overwrite single-slot `SlotWaits` state (`llm/endpoint.rs`).

## ABC engraving: what the rewrite leaves open (2026-12-22)

The order of larger work is in [`engraving.md`](engraving.md).

- **Not run on a device.** The Android path is tested on Linux through `kaijutsu-android-core`; the app was not rebuilt or looked at on a phone.
- **Parsed but not drawn.** `middle=` and `stafflines=`. `clef=treble-8` draws a plain treble clef without the 8.
- **Marks on a note inside a chord** (`[!1!C!3!E]`, in the standard's own example) are not parsed.
- **An inline `Q:` is drawn but not played.** `midi.rs` reads only the header's tempo. Dynamics, hairpins and articulations are not played either: every note has one velocity.
- **A length with no single written value is rounded down.** `A5` with `L:1/8` draws a half note; notation ties a half note to an eighth.
- **A chord draws one length.** Notes of different lengths in one chord (`[C2E4]`) all take the chord's.
- **Overlays play in turn.** The page starts `A4 & c4` together; `midi.rs` plays one layer after the other.
- **A tuplet stops at a parenthesis or takes a barline as a note.** `(3A(Bc)` groups only the A, and `(3A|Bc` counts the bar. A slur that opens on the first note, `(3(ABc)`, is read correctly.
- **The tui can shrink one system.** `fit_svg_cells` fits each system to a row limit, so a tall one (a title, many staves) gets a smaller staff than the rest.
- **Android encodes and decodes a PNG for each system.** Raw pixels across JNI would skip both; the Kotlin side would have to change.
- **Text width is estimated** (`ir::text_width`), because each renderer picks its own font. A wide font can bring words closer than planned.

## Anticipation and commitment — iteration order

The kernel coordinates anticipation and commitment on the shared pulse. Iterate through one observable performance with producers at different speeds; each change should improve that flow, remove a competing mechanism, or establish a testable contract. Keep model placement independent of this work. `docs/audio-io.md` and `docs/time.md` record the timing and placement rules.

1. **Keep interaction dependable.** Continue the kaish/rc caller migration alongside the following steps (`docs/rc.md`). Each migrated caller must retain identity, cancellation, complete output, and terminal settlement, with the old path removed. These are the means of playing the instrument, so verify them through the actual client as well as unit tests.
2. **Prove different producer speeds on one pulse.** Done: `crates/kaijutsu-server/tests/timeline_commitment_wire.rs` drives controlled producers against manual beats through the SSH client. Fast, slow, obsolete, and failed producers share one pulse; stale output never commits; a failed producer plays its declared fallback once.
3. **Align execution with that proof.** Audit admission through completion and commitment against exact work ownership and intended musical time. Keep slow preparation outside timeline locks; give attempts bounded resource admission and explicit cancellation/shutdown behavior. Preserve a small synchronous commit step. Use existing runtime and resolver seams; delete superseded paths as the scenario starts passing.
4. **Expose the feedback needed to play.** `kj transport work --track` reports each attempt's intended tick, admission, start, readiness, basis validity, and disposition (committed, fallback with its reason, cancelled, superseded), with the estimate and planned preparation tick beside them, as a table and as JSON. Producers report measured queue and compute time on results and errors, and each timeline keeps the newest 32 samples per resolver (`docs/time.md`). The model output resolver's estimate is the performer's largest recent sample, and the musician tick script targets by it ("Lead time from measured cost: what is open"). Open: CAS preparation's estimate is a fixed guess; transfer durations wait for media delivery in the scenario. Measure under overlap before choosing lead-time targets; avoid turning unmeasured percentiles into guarantees.
5. **Exercise replacement, then extract.** Run the same scenario with one real producer and CAS/SFTP media delivery, observing it through a client and audiod when hardware is available. Use the evidence to choose which model-specific behavior becomes an optional tool or resolver adapter. `kj audio beats` is a candidate; its new home remains undecided. Remove the kernel dependency and obsolete verb only with a verified replacement or an explicit decision to drop the feature.

The first day's useful checkpoint is a repaired interaction path and a repeatable scenario that exposes the next scheduling gap. A controlled failure is useful evidence; a new model integration is not required to prove the coordination contract. Update the checklist as each step lands, and correct adjacent docs/comments in the same change.

### Measure and recover admitted timeline work

Live model score work now binds an absolute target and a seed/score basis at admission, with turn-owned delivery and timeline-owned cancellation. The old completion listener is deleted. Controlled SSH tests exercise both the generic producer scenario and timed `kj drive`, including the shipped musician tick script (`docs/time.md`). The basis deliberately excludes the changing conversation, tool inputs and cross-track heard view. Broader dependencies need an explicit projection; current model handoffs do not automatically replay their producer on invalidity.

CAS preparation has a process-wide limit of four operations. An uninterruptible host read retains its slot even after its owner is cancelled; four stuck reads would stop further CAS preparation until a read returns or the process restarts. Timeline deadlines still settle waiting work and the pulse keeps advancing. The 20 ms cost estimate remains an initial guess, not a measured size/queue model. The open-work bound counts operations, not bytes; ready-source and committed CAS residency still need measurement before admitting large rendered artifacts through this adapter (placed clips carry small records referring to media in CAS).

Feedback retains its original source anchor when available and retries missing anchors or failed writes on subsequent pulses. The delivery cursor and bounded work history remain live state, not restart recovery or durable work provenance. A persistent write fault also holds later feedback behind the failed event. Measure and design recovery before promising durable admission or delivery.

---

## Architecture & System Design Backlog

- **Idle conversation reset policy:** LRU eviction resets semantic conversation history, making stored edits visible on next turns.
- **Turn execution & shell settlement:** Durable per-audit records lack edit actors; failed doc acceptances poison contexts until restart; async shell results can store empty envelopes.
- **Render live mirror:** Separate selection state from folds so the app can render its mirror over both without rebuilding `RenderBlockStore` per version.
- **Per-cast turn token budget:** Replace the removed iteration cap with a per-cast/model cumulative input+output token budget across turn model calls.
- **Lazy file documents:** Ordinary reads should not require durable documents; persist unsaved editor content with recovery metadata.

---

## Renovation Review (2026-10-14) — Remaining Open Items

### Behavior Gaps
- **2.3 Approval Task:** `approval_resume` runs approved commands inline in its single task, stalling ask delivery for every context.
- **2.6 Startup & Admission:** The submit-rc race, `interrupt.hard()` on persistence failures, and turns running without admission permits.
- **4.6 Block Tools Scope:** Block and task tools edit any context a caller's `BlockId` names, breaking focus boundaries.
- **4.7b Hydration Splitting:** Notification, Resource, Task, Error, and Drift blocks inside open model batches flush during hydration.
- **2.2 File Caching:** Clean cached files keep serving after delete or rename; `MountBackend` never invalidates caches.
- **5.3c Block Copying:** `cherry_pick_block` drops metadata; correct copying requires dedicated block-store minting APIs.
- **3.1 Council Synchronization:** Council shadow's `CREATE` lock drops before `run_create_lifecycle`, so a second concurrent call can find the shadow and judge it before its stance is written, recording a miss (`council/shadow.rs`). The double prime is gone.
- **Shadow priming spends the judge's window.** The prime now runs inside the judge read's 30 s deadline, so a cold judge server's slow create can time the ask out. An eager prime started from `consult` once a council will judge would restore the head start.
- **A fork of a shadow lands its document in the default workspace.** `publish_fork` writes the document row with the store's default workspace (`block_store.rs`), and `kj workspace bind` moves only the context row, not its document or its shadows' documents.
- **6.3 MIDI Cues:** CAS-backed ABC cues do not play because `dispatch_midi_cue` has no prefetch path.
- **7.2 App Rpc Actors:** App spawns new `RpcActor` on every cache-miss context switch, losing collapse state.
- **7.3 UI Layout Handling:** App input/scroll handlers fire on every screen; split panes draw main cells; shell dock misses cursor/selection tracking.
- **5.4 SFTP Rename & Symlinks:** `posix-rename` fails to detect duplicate names for files and is non-atomic; `getattr` follows symlinks.

### Clarity Items
- **1.7 Hydration & Errors:** Two hydration loaders; `promote_context` returns raw SQLite errors on label conflicts; `publish_batch` takes one lock per message.
- **3.3 Database Indexes:** `list_bump_flavors` lacks program filters.
- **3.5 Approval Database:** `approval_identity` locks DB up to four times per call; `approval_ledger::claim` has test-only callers; `rules::revoke` is non-transactional.
- **8.2 Index Watcher:** Index watcher treats closed streams as timeouts; corrupt `context_id` blobs are skipped silently.

## Additional System Subsystem Debt & Open Items

### Capability & Roster Management
- Capability names and layout need a redesign sweep (`Instance`/`Tool`/`Facade` vs broad grants vs bare verbs).
- Worker loadout entries still point at house verbs (`kj ledger`, `rc`, etc.) via clap schemas and held-ask text.

### Shell & Execution Settlement
- `did_spill` misses nested spills (kaish, open upstream).
- No timeout knob on server kernels for wire timeout tests.
- Failed wakes after completion notices are never retried.

### Upstream Dependencies & Workarounds
- Kaish positional suffix expansion `${0%.kai}` evaluates to empty values.
- `ls -l` prints host owners as numeric UIDs instead of names through `MountBackend`.
- OSC 8 hyperlinks wait on Ratatui span attribute support.
- Hi-res wheel (v120) blocked at winit/sctk.
- `ExecResult.output` cannot carry structured data past kaish's output limiter.
- `vte` 0.15.0 drops control bytes after chunked partial UTF-8 codepoints.

### Hard-linked workspace files are rewritten in place
`LocalBackend::write_mounted_file` replaces a file atomically unless the file
has other hard links; then it truncates and rewrites in place so every alias
sees the update, and a failed write there can leave the file truncated. A
durable alias update needs a different mechanism (e.g. one canonical name per
inode, with the aliases as symlinks).

### A forked child can hold a test's `kernel.lock`
`KernelLock` is an `flock` on an open file description. `bootstrap` takes and
drops it, then the in-process server takes it again; a child forked by
another test in the same process between those steps (the acp e2e tests spawn
`kaijutsu-acp`) holds a copy until it execs, so the server's non-blocking
acquire refuses. Seen once in a loaded full-suite run
(`a_person_s_session_with_no_character_is_refused_and_names_the_option`,
`kaijutsu-acp/tests/kernel_e2e.rs`); it passed 3/3 alone. A short bounded
retry in the in-process acquire, or `bootstrap` handing its lock to the
server, would close it.

### Test stacks: the kaish-sized test thread
Every test that hosts a kernel runs its runtime on a 16 MiB thread through
`kaijutsu_kernel::run_test_on_kaish_thread` (server tests reach it through
`common::run_local`; kernel unit tests through `on_rc_thread`; the acp test
kernel through `spawn_kaish_thread`). Remove that pin, and run these tests on
the default 2 MiB test thread again, when one `kj context rotate` nest fits
there in a debug build.

A debug-build rotate nest needed 2.1 MiB. With `kj` parsers cached
(`kj::try_parse_cached`, warmed in `KjDispatcher::new`) and every async verb
awaited through `kj::boxed`, it needs about 1.25 MiB, and the kernel lib
suite passes on 2 MiB threads. Before removing the pin, measure the server
wire suites on 2 MiB and keep a sensor that fails when a nest outgrows it
(`dispatch_future_stays_small` covers only `dispatch`). Kaish's
`execute_stmt_flow_dispatch` is 127 KB a frame, twice per nest.

## Technical Debt & Subsystems

### Audio & MIDI
- **Offline analysis:** `kj/audio.rs::audio_beats` starts a blocking task for each request without concurrency limits, decoded sample bounds, or inference cancellation mechanisms.
- **Audio nodes:** Keep jobs are in-memory on both sides (`KeepJobs`, `takes.rs::Pool`) and cannot survive kernel restarts; profile edits load only on connection/reconnection.

### VFS
- **CLI VFS bypass:** `--out` writes in `kj cas get`, `kj block cat`, and `kj block original` bypass VFS mounts due to synchronous dispatcher limitations.

### Editor & Vi
- **Terminator reconcile:** `mirror_ops` reads blocks and conditionally deletes terminators in two separate block-store calls, risking race conditions if modified externally.
- **Lossy text round-trips:** `EditorCore::insert_at` normalizes text and strips trailing newlines, leaving buffers short of final newlines until hydration.

### Retries & Rate Limits
- **Error classification:** Statuses now share `LlmError::from_http_status` (4xx other than 408/409/425/429 and unreadable replies are permanent, and the Decisions API retry list shares that table through `http_status_is_transient`; retries stop at `MAX_LLM_RETRIES`, 2). Still open: a 2xx body that fails to parse in a non-streaming call, and 503 bodies outside OpenAI's error shape, were not checked against live providers; `CompletionError` and `LlmError::ApiError` raised from stream-start `Unknown` kinds remain retriable. OpenAI billing codes other than `insufficient_quota` and `billing_error` (e.g. `billing_hard_limit_reached`) still read as a retried 429, and the chat path checks `code` and `type` while Responses takes `code` first.
- **Lock contention & burst limits:** Concurrency limits and queue timeouts need tuning under heavy load, and SQLite locking across editor sessions and council megakernels stalls concurrent work.
- **Deadlines and timeouts:** Endpoints give free slots regardless of elapsed caller deadlines; long-running shell calls need robust timeout policy enforcement.

## The `done` verb and the senpai wake: what is left (2026-11-22)

The `done` rc verb, `kj drive --if-idle`, and the rule that a seat holding `drive` without `operator` reaches only itself, its senpai, and (with `senpai`) its direct kohai are in (`rc/mod.rs`, `kj/drive.rs`, `docs/rc.md`, "The `done` verb"). Tested on the mock provider; not yet run on the live kernel. Open:

- **Deploy.** A host made before this has no `kohai/done/S10-notify.kai`, and its `kohai/create/S10-binding.kai` lacks `drive`; `kaijutsu-server rc reseed` leaves a differing binding alone, so a live kohai needs `--force` or a hand edit, then a new context (a loadout is copied at create).
- **A drive into a busy senpai can still leave a seed.** `kj drive --if-idle --prompt …` checks for a running turn before it writes the prompt, but a turn that starts between that check and admission leaves the prompt block in the log with no turn of its own. The atomic admission prevents a second turn.
- **Whether the gate sees the script.** The `done` script runs `kj drift push` and `kj drive` as the system caller on the kohai's context. Check on the live kernel that neither waits on a gate ask or a drift ask.
- **A senpai has no clean way to message a person.** The senpai does not hold `done` on purpose: offering `done` makes a context call it to end an autonomous turn, which a senpai woken by a kohai report should not have to do. It needs a tool of its own that reaches a person without that effect, for the cases where it stops to wait for one. A drift into a root console already holds for the person's answer and raises an ask, so that edge is one place to start. The person-facing text of `done`'s description is reached only by a context whose senpai is a person, such as a coder under one.
- **One verb call per turn, not per task.** A kohai that calls `done` and is driven again fires `done` again; a senpai that drives it in a loop sees one report per turn.

## Reviews of the refusal ask, response shaping, and senpai scoping

Findings from an Opus review of `8b346f61..HEAD` (Claude's own findings, the refusal stop and `declined` through `done`, are fixed; these belong to the other two authors or are small) and a second Opus review of `d80a29ad..HEAD` (the ask's races and the default-on `phase` are being fixed on their branches; these are the rest).

- **`rotate --handoff` beside `kj handoff note`.** S16 still injects the character's notes when a `--handoff` brief is given, so the successor reads both. Prefer one mechanism, and say in `S17-predecessor.kai` what `ROTATED_HANDOFF` does.
- **The narrowed senpai loses verbs a signoff may plan on:** `kj transport`, `kj context set`, `kj context hydrate --clear`, `kj context conclude|promote`, `kj system`. It applies to a new or rotated senpai only.
- **Banto's tick writes a trace block per tick** (about 1,440 a day in a console's log) and a model-visible error block on every failed tick.
- **A bare `senpai drift banto`** resolves a label; where a banto is the console, the drift is held for a person and the wake script runs before the release. Use `.senpai` or the real label.
- **File cache: a window remains where a reload can overwrite an edit.** A reload now checks, under the cache lock and before replacing the text, that the entry is still clean with the same marks, and a `getattr` error other than not-found no longer evicts. Editors still edit the block first and call `mark_dirty` afterward, so a reload that snapshots and replaces between those two steps sees a clean entry and clobbers the edit. Closing it means making the edit and `mark_dirty` one step, or comparing block text. The cold-load path can still race a concurrent insert, and the cache lock is now held across the block store's synchronous calls (no deadlock found; the store's internal locks were not audited).
- **One corrupt `context_id` row disables the whole index** (`kaijutsu-index/metadata.rs`): loud as intended, but the only repair is deleting `index_meta.db`.
- **A refusal whose ask cannot open leaves a held context with nothing to answer.** No performer, a failed reviewer route (retired senpai, no reviewer above, a cycle), or a failed error-block write is only logged. A prompt or `kj context rotate` still moves the context; nothing tells the senpai.
- **A plain `kj drive` can queue behind a person's prompt.** If an allow settles while that prompt's turn is admitted but has not reached `begin_turn`, the latest turn still reads `refused`, the release succeeds, and the non-idle drive queues a second turn.
- **Derived `phase` differs from the model's own.** A text-only reply with no reasoning hydrates as plain text and is never tagged, so the same position is `final_answer` or nothing depending on whether reasoning preceded it; an autonomous text-only reply followed by a kernel nudge and more tool calls is tagged `commentary`; `partial_answer` is never produced. Whether the server tokenizes `phase` into its cached prefix is unknown. A continuation over the WebSocket is unaffected (it compares role and content).

## Orientation, quoting, and `kj context info`: what is left (2026-11-22)

- **`kj help` is at its size limit.** `crates/kaijutsu-kernel/docs/help/kj.md` is 4,066 of 4,096 bytes, so its `<command>` placeholders are unquoted. Raising the budget, or moving the verb groups out, would let them be.
- **A label or path containing `'` still breaks a single-quoted hint.** The hints quote an interpolated id, label, or path with plain single quotes and do not escape an embedded `'`; the scanner in `kj/hint_quoting_tests.rs` checks the template, not the value. Escape in the hint builder or restrict labels.
- **The hint scanner reads one source line at a time.** A command split across string-literal lines, or a placeholder inside a multi-word single-quoted argument, is not checked.
- **`kj ledger list` has no reviewer filter,** so the arrival card says "Asks pending on this kernel", not "waiting on you". `kj ledger bumps --context` still resolves only live contexts.
- **`kj context info` has no drift-queue count:** the router's `staged_len` is not per context. Its gate-judge line is tested only for the no-judge case.
- **The rc layout** (88 link files, an `S` prefix nothing reads) and the console and banto roles are written up for a decision: layering the shared scripts with per-directory overrides, a phase letter in place of `S`, a sleepy `console` rc, and a banto context created by bootstrap and left unattached.

## MCP resource subscriptions: what is left

- **The binding cache has no single writer** (kaibo, 2026-12-06; predates the URI lock). `binding()`, `binding_checked`, and `list_visible_tools` read a binding, await, then insert it into `bindings` unconditionally, unordered against `set_binding` and `clear_binding` (which are not ordered against each other either). A read that started before `kj binding reset` can put the old grants back in the cache, and `list_visible_tools` re-persists a binding whose `name_map` grew, undoing the reset durably. That also defeats the subscribe insert check. One per-context binding lock (or a generation number checked at every cache write) would order them. A DB read fault at a subscribe's start reads as unbound and skips the check.
- **A release removes a row by key, not by identity.** A clear or narrowing release queued behind a same-key re-subscribe (the binding restored mid-subscribe) removes the new row and stops its stream; `rollback_subscribe` checks ownership, `release_subscription` does not. A release made with no server resolves the instance when it runs, so after an unregister and a re-register of the same id it can unsubscribe the new server. A background release waits on the URI lock without bound.
- **Narrowing a `*` binding tears nothing down.** `set_binding` computes departures from `candidate_instances()`, which does not expand `*` (`mcp/binding.rs`), so `kj binding revoke '*'` leaves rows and streams for instances the new binding no longer allows.
- **Subscribe does not gate the target on the caller's binding (needs Amy).** `builtin.resources` `subscribe`/`read`/`list` reach any registered instance, bound or not; the insert check refuses only a binding revoked during the subscribe. A subscription to an unbound instance therefore survives `clear_binding`, which sweeps only the instances the context bound. Gating the target would make bindings narrow resources too.
- **A hung server read stalls its URI's unsubscribe.** `subscribe` holds the `(instance, uri)` lock across `server.subscribe` and the first `read_resource`, neither bounded by the subscribe itself, so a hung read holds the lock until the caller's own tool-call timeout cancels it. A direct `unsubscribe` of that URI waits behind it; teardown paths (unregister, unbind, `clear_binding`) return within their window and finish the queued release in the background once the lock frees. Bounding the subscribe's own upstream calls would close it.
