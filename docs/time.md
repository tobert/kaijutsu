# Time and pulse coordination

Kaijutsu's timing substrate (`hyoushigi`) coordinates model turns, musical composition, and real-time audio on one clock.

## The one timebase

- **Scheduled-periodic kernel beat grid:** The kernel beat scheduler drives the canonical beat grid, emitting discrete ticks at each track's tempo (`kj transport tempo`). `metronome.toml` configures the sink's click, not the grid.
- **Emission wall-clock stamps:** Every clock emission and cue carries a wall-clock `Instant` alongside its logical tick so downstream sinks can measure latency and drift.
- **Sink back-dating:** Sinks back-date events from hardware or network sources by measured offset and buffer latency to align them with their logical beat position.
- **Stale event rejection:** Observations or inputs arriving after their target tick window has closed are rejected.
- **Drop missed beats:** When the kernel or an attached context stalls, missed beats are dropped rather than replayed. The clock advances to the live position and intervening spans apply their fallback policy.
- **Local phasor free-running:** Local oscillators and phasors free-run within a tight deadband for smooth sample interpolation between kernel ticks.

## Anticipation and commitment (*Hyoushigi* / 拍子木)

*Hyoushigi* coordinates producers running at different speeds on the shared pulse.

### Resolver contract
Each producer implements `Resolver`:
- `estimate_cost`: Expected wall-clock duration to compute the result.
- `compute_basis`: Content hash representing the input equivalence class.
- `resolve`: Owned, `Send`, `'static` future producing the content.

Resolver start and each poll run on the beat path and return without blocking. Slow work (model inference, CAS fetches) belongs behind the resolver's own bounded admission queue.

### Basis validity, readiness, and commitment
1. **Speculation:** At `speculate_at` (target start minus lead time), the resolver snapshots its input basis and starts async computation.
2. **Readiness:** Results must be ready before the commit deadline; late results are discarded.
3. **Commitment:** At the commit deadline, the basis is recomputed. If it matches the speculated basis, the cell commits.
4. **Fallbacks:** When the basis diverges, or the resolver fails or misses its deadline, the cell applies its declared fallback:
   - `last-good`: Repeats the latest accepted content from the same performer on the same track.
   - `skip`: Leaves the span silent.
   - `literal`: Commits a static content reference.
5. **Manual intervention:** `kj drive --score-at <tick> --track '<track>' --fallback last-good|skip` forces evaluation or fallback at a tick boundary.

### Observable work history
- **`kj transport work --track '<name>'`:** Emits JSON describing current work items and the latest 256 terminal dispositions.
- **Rolling latency estimates:** Each work item keeps a 32-sample rolling latency estimate (queue wait plus compute) to refine future lead times.

## Tracks and score contexts

Each track is an isolated clock domain and execution lane.

- **Tracks and attachments:** The `tracks` table maps track names to attached performer contexts, tempo multipliers, and output routing.
- **Durable score contexts (`score-<track>`):** Hold the track's committed phrases. Attaching the first musician creates the score; it stays empty until a cell commits. An ABC phrase writes a source block with the notation and a linked MIDI block at the same tick. Both survive stopping the track.
- **RenderCue wire contract:** Cues on the beat wire are MIME-keyed and carry CAS hashes; raw media bytes stay out-of-band in CAS.
- **Transport control:** `kj transport` and `kj play` manage playhead state, sync, and track arming.

To give a context clock control, run `kj binding allow transport '<context>'`
from the console. For future contexts, add `kj binding allow transport` to
the performer's `create` lifecycle. The grant exposes `kj transport` in
`kj help` without giving the context `house` or `kj play`. The shell gate
still evaluates each submission. `kj transport repeat` also needs `drive`
and a track attachment.

**Recover a beat-driven watch.** After a cold kernel restart, a persisted
track is `dormant` until a context attaches, even if it was playing before
restart. Run `kj transport attach --context '<context>' --track '<track>'`
to restore the attachment and its cadence. The first attachment leaves the
clock stopped. Run `kj transport play --track '<track>'` to resume, then
check `kj transport list` for `playing`. A `dormant` track can still show a
nonzero attachment count because the table counts stored attachments.

To have a watch track (such as `banto-watch`) re-attach its live contexts and
resume automatically on server restart whenever it was playing before shutdown,
enable opt-in restart recovery with
`kj transport autostart on --track '<track>'` (or `off` to keep it dormant on
restart). A stopped watch stays stopped across restarts even when `autostart`
is `on`, and ordinary or musician tracks default to `off`.

Rotation detaches the predecessor before attaching its successor. It keeps
the wake and rotation cadences and the OODA armed state. It requests play
only if the stored track was playing. A stopped watch stays stopped.
To verify the next tick, find its run ID with `kj ledger runs --context '<context>' --verb tick`,
then check `script_count` and each script's exit code with `kj ledger runs '<run-id>'`.

To watch a musician in the TUI, run `kj transport list` and open the context
in the SCORE column with `kj context switch '<score-id>'`. Press `Ctrl+A` then
`s` to see the nearest ABC score engraved. Scripts can read the full score context ID and
playhead with `kj transport list --details --json`. The musician's own context holds its
instructions and turns. While waiting for the first staff, use
`kj transport work --track '<track>'` to see whether a phrase has started,
is ready, committed, or fell back.

## Open: structure tracks

Bars, meter, phrase grouping, sections and tempo could come from **structure
tracks**, whose cells are plans published at the tick they are declared, about
later ticks. Other tracks' models would read them as an input, as they read
`KJ_HEARD`. A plan about a tick at or before the playhead is refused, the latest
committed plan for a future tick wins, and the structure is hashed into
dependent work's basis. Not decided, including how two tracks' tick grids line
up when each counts from its own start.
