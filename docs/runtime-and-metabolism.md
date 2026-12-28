# Runtime Isolation, Beat Offload, Storage Metabolism, and Ambient Presence

Target architecture for keeping Kaijutsu responsive and bounded as models run
longer recursive loops, specialized characters multiply, and real-time tracks
play alongside active coding work. Part of [`systemic-plan.md`](systemic-plan.md)
(Waves 4 and 6).

## Why recursive loops and real-time clocks collide today

Four structural bottlenecks tighten as turn duration, concurrency, and track
lifetime grow:

1. One shared `RuntimePool` admission pool mixes 30-minute streaming turns,
   process-lifetime tasks, and latency-critical `tick`/`done` bursts.
2. Nested RC lifecycles recurse synchronously on the `LocalSet` call stack,
   requiring 16 MiB stacks on every kaish-capable thread.
3. `beat-scheduler` runs synchronous CAS reads, ABC-to-MIDI derivation, full
   score scans, and `KernelDb` locks directly on its single `current_thread`
   clock loop.
4. `hyoushigi::Timeline`, `BlockStore` poisoning, durable CAS, and `cas_reads`
   lack bounded eviction, single-document rollback, or artifact-scoped retention.

## Class-split `RuntimePool`

Current state (`crates/kaijutsu-kernel/src/runtime/worker.rs`):

- One `RuntimePool` with `default_pool_threads()` capped at 4 (`worker.rs:20`)
  and one shared `ADMISSION_CAPACITY = 64` (`worker.rs:29`).
- Streaming turns (`llm_stream.rs:929`), process-lifetime
  `approval_resume::run_delivery` (`approval_resume.rs:1127`), optional
  background work (`reviewer_wake.rs:221`, `summarizer.rs:157`), and short
  bursts (`beat.rs:1654` `tick`/`rotate`, `rc_lifecycle.rs:58` `done`,
  foreground `kj`) all consume permits from the same 64-slot pool.
- When the pool fills, `beat.rs:1654` logs a warning and drops the `tick` or
  `rotate` lifecycle silently.

Target design:

1. **Move daemon loops off pool admission while keeping fair delivery.** Run
   `approval_resume::run_delivery` on its own dedicated supervised task rather
   than permanently holding a pool permit, preserving its bounded fair delivery
   behavior (`approval_resume.rs:1179-1198`).
2. **Preserve worker re-entry (`worker.rs:335-374`).** A parent task awaiting a
   child must never deadlock trying to reacquire a saturated pool permit.
3. **Partition admission into three classes** (keeping `RuntimeSlot`'s opaque
   reserve-before-commit wrapper so callers like `beat.rs` retain atomic
   admission semantics):
   - **`Turn`:** long-lived autonomous or interactive inference leases; bounded
     independently (configurable concurrency) so active loops can never exhaust
     burst slots.
   - **`Burst`:** reserved thread lane(s) and separate semaphore for `tick`,
     `rotate`, `done`, hooks, and foreground `kj` verbs. Short execution
     deadlines keep bursts moving even when every `Turn` slot is occupied.
   - **`Background`:** best-effort, sheddable pool for `summarizer`,
     `reviewer_wake`, glossing, and indexing/GC passes.

## Trampolining nested RC lifecycles off the call stack

Current state (`crates/kaijutsu-kernel/src/rc/mod.rs`,
`crates/kaijutsu-kernel/src/lib.rs:86`):

- `KAISH_RC_THREAD_STACK = 16 MiB` exists because a single chain such as
  `kj context rotate` invoking `kj fork`, child `rc::run(...).await`, and
  `kj transport attach` recurses inline on one `LocalSet` stack
  (`rc/mod.rs:344`, `878`).
- Direct recursive callers include `kj/rotate.rs:728`, `kj/fork.rs:940`,
  `kj/attach.rs:60`, `kj/context.rs:1750`, `kj/drift.rs:446`,
  `kj/character.rs:931`, and `kj/hook.rs:1012`.
- Manual `boxed()` wrappers and `dispatch_future_stays_small` tests in
  `kj/mod.rs` hold future frames down, while `MAX_RC_DEPTH = 4` (`rc/mod.rs:124`)
  caps logical depth only, not accumulated Rust stack frames.

Target design:

- Build a lifecycle trampoline on the two mechanisms that already exist:
  `runtime::rc_lifecycle::submit` (`runtime/rc_lifecycle.rs:18-45`) and durable
  `rc_runs` / `rc_run_scripts` settlement (`rc/settlement.rs`).
- When a `kj` verb inside an RC script triggers a child lifecycle (`create`,
  `fork`, `attach`, `drift`), it enqueues the child run as a top-level `Burst`
  task and awaits a lightweight `oneshot` settlement receipt (instead of nesting
  a second `EmbeddedKaish` interpreter future on the parent stack).
- Preserve the invoking `KjCaller`, cancellation token, and existing
  `Invocation.rc_depth` across queued hops rather than minting a synthetic
  system caller (`rc_lifecycle.rs:19-46`). `MAX_RC_DEPTH = 4` remains enforced
  locally and informs cross-kernel causal budgets in
  [`opposed-mirrors.md`](opposed-mirrors.md).

## Offloading blocking work from `beat-scheduler`

Current state (`crates/kaijutsu-server/src/beat.rs:1010-1231, 1340-1399, 1597-1645`):

- `spawn_beat_scheduler` runs a single `current_thread` Tokio runtime on the
  `"beat-scheduler"` thread.
- Inside `process_track` it calls:
  - `materialize_committed` (`crates/kaijutsu-kernel/src/hyoushigi/mod.rs:379-475`),
    which holds `timeline.lock()` across synchronous `cas.retrieve`, CPU-bound
    `AbcToMidiDeriver::derive`, synchronous `cas.store`, and `BlockStore` /
    `KernelDb` inserts.
  - `publish_render_cues`, which calls `cas.retrieve` and
    `kaijutsu_abc::with_default_tempo` synchronously.
  - `transport_env`, which reads **all** `block_snapshots(track.score_context)`
    on every tick just to filter the last 8 phrases for `$HEARD`, and locks
    `kernel.kernel_db().lock()` to read the performer.

Target design:

1. **Snapshot-and-release materializer:** Under a brief `timeline.lock()`, copy
   newly committed `Cell` headers past `MaterializeCursor.high_water` and drop
   the lock immediately. Run `cas.retrieve`, `AbcToMidiDeriver::derive`,
   `cas.store`, and `score-<track>` inserts on a dedicated async materializer
   worker fed by a bounded channel.
2. **Pre-staged render cues:** Stage `RenderCue` payloads (via `PREPARE_MIME`
   and a small warm ring buffer) off-thread ahead of commit deadlines so
   `publish_render_cues` performs zero disk I/O on the beat tick.
3. **Zero-lock `transport_env` and off-clock admission:** Maintain a bounded
   in-memory 8-phrase `$HEARD` ring per track updated when cells commit, and
   cache the performer `PrincipalId` on `Attachment`. Move
   `beat.rs:1661`'s call into `runtime/admission.rs:117-119` (which locks
   `KernelDb`) off the clock loop as well. A `tick` reads zero full
   `BlockStore` snapshots and acquires zero `KernelDb` locks.
4. **Drop-safe bounded command ingress:** Replace unbounded `BeatRequest`
   channels with bounded channels carrying explicit backpressure metrics.

## Bounding memory, `BlockStore` recovery, and artifact-scoped CAS

### 1. Bounded `hyoushigi::Timeline` (`crates/kaijutsu-hyoushigi/src/engine.rs`)

`Timeline.history` and `Timeline.squashes` are already capped at
`HISTORY_LIMIT = 256` (`engine.rs:92`). Three fields still grow without bound
for the life of a playing track:

- `Timeline.committed: Vec<Cell>` (`engine.rs:208`)
- `Timeline.cas: HashMap<ContentHash, Vec<u8>>` (`engine.rs:210`)
- `Timeline.failures: Vec<FailureEvent>` (`engine.rs:216`)

Fix: add `committed_base: usize` and `failure_base: usize` offsets so old
entries trim past a fixed retention window without breaking
`MaterializeCursor.high_water` or `failure_water`. Pin RAM-only `Timeline.cas`
bytes and require ordered materialization acknowledgments (including partial
siblings, `hyoushigi/mod.rs:363-413, 441-493`) before trimming; surface a
lagging materialization gap as an explicit error rather than silent recovery.

### 2. Failed-commit rollback folded into the `storage.md` cutover (`crates/kaijutsu-kernel/src/block_store.rs`)

Today, if `journal_op` fails after `mutate(entry)` has already modified RAM
(`block_store.rs:1335-1355`), `entry.poisoned = true` stays latched until a
full server restart, wedging that context for every caller.

Steps 1–4 of [`storage.md`](storage.md) are already on `main`. Fold
single-context failed-commit rollback and companion-row atomicity into the
remaining SQL-row cutover (reloading committed rows or applying copy-on-write
state swapped in only after SQLite commit succeeds) rather than patching the
retiring `journal_op` path separately in Wave 4.

### 3. Artifact-scoped CAS boundaries and retention

[`artifacts.md`](artifacts.md) defines one unified model: **immutable
revisions, private by default, explicit this-revision and forward shares, and
independent ask and `Keep` pins**. Enforce `revision × reader × operation`
uniformly across bytes, metadata, listings, `/v/cas` shell reads, SFTP
(`sftp.rs`), RPC `Vfs` (`rpc.rs`), caches, and exports — a BLAKE3 digest is
never bearer authority.

Treat scopes as **grant presets** (not automatic supervisor-tree access):

| Preset | Default readers granted | Primary use |
|---|---|---|
| `context` | Owning context, its performer, and its `OwnerUserKey` | Draft renders, truncated shell spills, private working notes |
| `supervisor_tree` | Explicit preset sharing revisions among named roles under one supervisor | Patches and build outputs exchanged between `coder`, `reviewer`, and `kaishd` without granting `operator` |
| `track` | Performers and observers attached to that track (plus owner) | `KJ_LISTEN` audio renders and rehearsal score clips |
| `collection` | Principals granted read access to the named collection | Curated sound libraries with multi-model annotations |
| `house` | All authenticated characters with `reads_cas = true` | Shared SoundFonts, shipped reference assets |

Land this authorization contract *before* private `kaishd` transfers or
guardian-evidence sharing (keeping early staging on shareable fixtures).

**Retention classes and pin-safe mark-and-sweep GC:**

| Class | Examples | Lifetime |
|---|---|---|
| `ephemeral_spill` | Truncated shell output (`[cut: ...]`), transient `KJ_LISTEN` renders | Short TTL; eligible for GC after owning context rotates or archives unless promoted to an artifact |
| `session_work` | Patches, `kaishd` test/build artifacts, rehearsal `audio keep` takes | Retained while owning context/track lineage is live plus grace window; promotable to `library` |
| `pinned_evidence` | `council_evidence` rows, deploy/audit snapshots | Immutable; refused by manual `kj cas rm` and GC for audit retention window |
| `library` | Curated sound libraries, SoundFonts, named collections | Durable until explicitly removed by a person |

Run deterministic mark-and-sweep GC (`kj cas gc --dry-run` first, then scheduled
on the `Background` pool): respect **every** alias, independent ask/`Keep` pin,
active staging object, and concurrent publication, plus retained `blocks` media
hashes and active `Timeline` references. Compact `cas_reads` rows past the raw
audit window into hourly rollups by `(character, route, allowed)`.

## Operational weather and ambient presence

Coding workers do not benefit from a forced shared metronome. They already
generate an **emergent operational rhythm**: test bursts in `exec/`,
`KernelDb` lock waves, model TTFT and token-rate swells, prompt-cache warm/cold
transitions, and asks opening or resolving.

Harness those signals as subtle ambient presence so a person can *hear* the
system working without polling dashboards:

1. **Zero-lock, off-clock `SystemWeather` aggregator** sampling existing
   sensors every 1–2 s off the beat thread (no new storage tables), publishing
   **stale-aware, privacy-filtered** snapshots that exclude labels and metadata
   from `isolated-*` and private assist contexts:
   - `KernelHudStore` (`crates/kaijutsu-kernel/src/hud.rs:18-36`): aggregate
     across visible per-context HUD entries (active turns, aggregate `tps`,
     median/p95 `ttft_ms`, in-flight `judging` calls).
   - `ConfinementHandle::snapshot_telemetry()`
     (`crates/kaijutsu-confinement/src/lib.rs:248-260`): **local** cgroup
     slice reads (`service/` vs `exec/` CPU deltas, memory usage,
     `psi_cpu_some_avg10` / `psi_io_some_avg10`, `pids_current`), kept distinct
     from remote `kaijutsu-kaishd` provider heartbeats.
   - Sequencer and ledger health: `KernelDb` lock wait p95, `RuntimePool` queue
     depth per class (`Turn` / `Burst` / `Background`), pending asks, and
     recent commits/rotations.
2. **Fast continuous layer (zero LLM calls):** Write smoothed `[0.0, 1.0]`
   channels to `/run/pulse/weather.json` (and publish on a `FlowBus` `Timing`
   topic so slow listeners drop stale frames). A lightweight MIDI bridge or
   `kaijutsu-xr` room view maps them gently:
   - `exec/` CPU/PSI swell drives subtle rhythmic subdivision or filter movement.
   - Provider TTFT / waiting turns drives sustained tension or harmonic suspension.
   - Open person ask sounds a quiet recurring interval until answered.
   - Settled wave / idle settles to an open low-density drone or silence.
3. **Slow musical phrase layer (beat-attached `musician` chair):** Add opt-in
   `KJ_LISTEN_SYSTEM=1` to `assets/defaults/rc/musician/tick/S10-drive.kai`
   (beside `KJ_LISTEN` and `KJ_LISTEN_INPUT`) injecting a compact two-line
   weather summary into an ambient chair (for example `pads` or a `presence`
   chair waking every 64–128 beats). Because it reads `/run/pulse/weather.json`,
   it adds zero `KernelDb` or `BlockStore` pressure to the tick path.
