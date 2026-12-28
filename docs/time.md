# Time and pulse coordination

Kaijutsu's timing substrate (`hyoushigi`) coordinates model turns, musical
composition, and real-time audio on one clock.

## The one timebase

- **Scheduled-periodic kernel beat grid:** Drives discrete ticks at each
  track's tempo (`kj transport tempo`). `metronome.toml` configures the sink's
  click, not the grid.
- **Epoch-ns stamps:** Wire clock emissions (`BeatSync`) and cues (`RenderCue`)
  carry `epoch_ns: u64` (UNIX epoch nanoseconds) alongside logical ticks.
- **Sink back-dating & stale rejection:** Sinks back-date by measured offset
  and buffer latency; observations past their target window are dropped.
- **Drop missed beats & local phasor:** Stalls advance to the live tick and
  apply fallbacks instead of replaying missed beats. Local phasors free-run
  between kernel ticks.

## Anticipation and commitment (*Hyoushigi* / 拍子木)

Each producer implements `Resolver` (`crates/kaijutsu-hyoushigi/src/resolver.rs`):
`id`, `estimate_cost`, `compute_basis`, `resolve` (plus optional
`can_respeculate`, `source_block`). Start and poll run non-blocking on the beat
path; slow work lives behind a bounded admission queue.

1. **Speculation:** At `prepare_at` (`WorkStatus` field; target minus lead
   time), snapshot the basis and launch async work.
2. **Readiness & commit:** Late results are discarded; at commit, matching
   basis commits the cell.
3. **Fallbacks (`Fallback` enum):** `UseLastGood`, `Skip`, or
   `Literal(ContentRef)`. `kj drive --score-at <tick> --track '<track>' --fallback last-good|skip`
   forces evaluation or fallback (`literal` is not exposed on the CLI).
4. **Work history:** `kj transport work --track '<name>'` emits JSON with live
   work and the latest `HISTORY_LIMIT = 256` terminal dispositions.
   `COST_WINDOW = 32` is kept **per resolver** (`MEASURED_COST_SAMPLES = 8`
   newest samples feed `measured_cost`).

## Tracks and score contexts

- **Schema (`tracks` + `attachments`):** `tracks` stores `track_id`,
  `period_ms`/`period_ns`, `beats_per_phrase`, `playhead_tick`, `playing`,
  `score_context_id`, `clock_kind` (`kj transport clock system|modeled`),
  `deleted_at` (`kj transport delete`), and `autostart`. Attached contexts live
  in `attachments` (no tempo multipliers or output routing columns on `tracks`).
- **Score contexts (`score-<track>`):** Persist committed ABC source blocks and
  linked MIDI sibling blocks.
- **`RenderCue` payloads (`CuePayload`):** Carry CAS hashes (`audio/wav`, etc.)
  **or** `CuePayload::Inline(Vec<u8>)` (used by bare `kj play <path>`).
- **Transport vs. play:** `kj transport attach|play|repeat|autostart|clock|delete`
  manages tracks and arming (requires `transport` grant; `repeat` also needs
  `drive` and an attachment). `kj play` plays immediate samples or schedules
  clip cells with `--track` prefetch.

After a cold kernel restart, tracks with `autostart = off` (default) return
`dormant` until re-attached and started (`kj transport autostart on --track '<track>'`
auto-resumes watches that were playing before shutdown). Rotation detaches the
predecessor before attaching the successor and preserves cadence/OODA state.
Inspect ticks via `kj ledger runs --context '<ctx>' --verb tick` and watch
scores in the TUI with `Ctrl+A s`.

Open direction (structure tracks for shared bars/meter/form/tempo) is tracked
in [issues.md](issues.md).
