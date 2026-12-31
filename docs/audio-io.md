# Audio and MIDI hardware I/O

Kaijutsu keeps kernel coordination, model execution, and hardware timing
separate ([time.md](time.md)).

- **Kernel (`kaijutsu-kernel`):** Timing, tracks, `hyoushigi` anticipation,
  persistence, and `AudioNodeRegistry` (`crates/kaijutsu-kernel/src/audio_nodes.rs`).
  Links no audio drivers or hardware FFI.
- **Audio daemon (`kaijutsu-audio-runtime`, binary `kaijutsu-audiod`):** Owns
  ALSA/cpal PCM streams, in-RAM rolling capture histories, physical MIDI I/O,
  and bounded CAS prefetch for playback.

## Nodes, identity, and commands

- **Attach & identity:** `attachAudioNode(node, instance, commands)` requires
  `node = audio/<host>` matching the authenticated live character
  (`kaijutsu-server add-key '<key>' --as 'audio/<host>'`; `contrib/install-audiod.py --identity`).
  `audio/` nicks are refused on `attachPeer`. Stale connection teardowns never
  evict newer instances; fatal refusals stop the client with the reason
  (systemd restarts every 5 s).
- **Closed command set (`AudioNodeCommands`):** Only kernel code calls
  `inventory`, `midi_window`, `keep`, `keep_status`, `keep_retry`,
  `keep_cancel`, `keep_release`, `keep_read`.
- **CLI surface:**
  - `kj audio`: `devices`, `notes`, `keep`, `snapshot`, `keep-status`,
    `keep-retry`, `keep-cancel`, `beats`, `render` (`listen` grants `devices`/
    `notes` and passive MIDI inventory; `render` grants offline SoundFont CAS
    render; mutations need `house`).
  - `kj midi`: `list`, `show`, `send`, `identify`, `panic` (device profiles in
    `/config/midi/devices/*.md`).
  - `kj play`: bare `kj play '<path>'` broadcasts an immediate inline
    `RenderCue` (`lead == 0`) to every attached render sink; its reported
    listener count is the FlowBus receiver count, not confirmation that a
    sink decoded or played it audibly. `--cas` sends only the content hash
    and each sink resolves it by its own route (the audio role via
    `Audio.openCas`). `--track` schedules a `Clip` cell with `PREPARE_MIME`
    prefetch. Track arming lives in `kj transport attach`.

## Audio transfers

Playback CAS prefetch and retained capture takes use bounded transfers over
the audio subsystem; role boundaries and the unchanged Android user-key path
stay in [ssh-subsystems.md](ssh-subsystems.md).

- **CAS prefetch (`Audio.openCas` / `AudioCasReader`):** The rig opens one
  canonical CAS digest; the server checks the live rig and effective CAS
  grants before revealing size and records one audit row per object. The
  connection-bound reader serves bounded ranges inside that size and
  rechecks live standing and grants on each range. The daemon prefetches off
  the DJ loop on its own connection: object size and queue depth are
  bounded, one resolve runs at a time, and an outcome queue under pressure
  parks the worker rather than the DJ while obsolete scope outcomes are
  discarded. The complete object is verified against its digest before it
  is cached. Cache hits serve local bytes without rechecking server grants;
  the endpoint/kernel/principal namespace is the cache-reuse boundary, so
  later grant changes do not retract cached bytes. A missing or refused
  `openCas` fails loud with no fallback.
- **Retained keeps (`AudioNodeCommands.request`, `pull-v1`):** `keep` is a
  typed `pull-v1` request naming job, attempt, source, generation, and
  window. The daemon encodes an immutable in-RAM take (no staging file) and
  answers `keep_read` with bounded raw chunks at checked offsets. The
  kernel pins the node, instance, principal, and current attachment; pulls
  the take; verifies length, hash, server-owned MIME, and the PCM manifest;
  commits to CAS; then sends the idempotent `keep_release`. Only the current
  ready attempt and hash can be read or released. Full-artifact pulls are
  capped in flight; a short slot wait defers rather than fails the job, and
  per-chunk and whole-pull deadlines bound a stalled daemon.
- **Ownership, protection, and retry:** `kj audio keep` and `kj audio
  snapshot` need a joined context with `house`; only the job's actor or
  requester reads or controls it. `keep-status` reports `protection`:
  `kernel-cas` after CAS acceptance, `daemon-ram` while a ready take is
  protected, `unconfirmed` while reserving or cancelling, and `none` for a
  cancelled job before CAS acceptance or a pre-ready failure. `keep-retry`
  accepts only a failed pull with a protected preflight and no protocol or
  content-validation error; malformed replies or content/format failures
  quarantine the job and refuse retry. `keep-cancel` reconciles
  asynchronously and reports an unresolved job if reconciliation times out;
  protected bytes remain until the daemon acknowledges release.
  `--hold-pcm-keep` refuses PCM keeps, reads, and retries while MIDI keeps
  continue.
- **Ordered daemon commands:** Queued node commands run one at a time in
  arrival order without waiting for the health tick; health checks and
  shutdown stay live while a handler runs. Pulls and prefetch stay off the
  audio callback and beat path.
- **Versioning:** `pull-v1` and `Audio.openCas` require matched
  kernel/server/`audiod` versions: a node without `pull-v1` is refused, old
  staging requests are rejected, and missing `openCas` fails loud. Inline
  paths are unchanged.

## Device discovery, policy, and supervision

- **Discovery:** Polls `/proc/asound/cards` and `/proc/asound/pcm` every 0.5 s
  without opening devices (`<card id>:<device>` survives renumbering;
  `kaijutsu-audiod --list-devices`).
- **Policy (`audio.toml`):** Reads `/config/client/<host>/audio.toml` then
  `/config/client/default/audio.toml` every 5 s (invalid files are rejected,
  keeping the active policy; nothing opens before first read). Defaults:
  `[pcm.inputs] include = ["usb-audio"]`, `[pcm.output] prefer = ["system"]`,
  `[retention] midi_minutes = 10` (max 60), `pcm_minutes = 5` (max 30).
  `--output`, `--music-input`, `--no-music-input`, and `--exclude` override
  for one process.
- **Native rates & duplex ordering:** USB cards open via `plughw` at 48 kHz
  when offered, else native rate nearest 48 kHz — **no resampling** on capture
  and **no CPU affinity** (optional `SCHED_RR` via `--rt-priority`, default 0).
  Playback always opens **before** capture on a shared card (starting playback
  during capture wedged USB audio hardware). With the `system` output target
  the card is unknown, so **every playback-capable input waits until `system`
  output is open** (`crates/kaijutsu-audio-runtime/src/device_supervisor.rs`).
- **Supervision & warm-up:** Opens run off-thread (5 s timeout, 0.5 s → 10 s
  backoff, 3 empty reopens = `wedged`, no frames for 3 s = reopen). Capture
  threads (`kaijutsu-pcm-in`, `kaijutsu-pcm-rd`) discard warm-up frames until
  the stream holds within 1000 ppm over 200 ms (5 statuses; 1.5 s
  `WarmupTimeout`), validate `CLOCK_MONOTONIC` `htstamp - delay / rate`, and
  recover xruns in place (6 xruns / 10 s reopens as a new generation). Clock
  offset tracking aligns cues without resampling.

## Retained MIDI/PCM capture, snapshots, and `kj audio notes`

- **Retention limits:** Default rolling store is sized by
  `for_retention(policy.retention.pcm())` (default 5 min, max 30 min;
  `PcmHistoryLimits::default()` base 60 s / 16 MiB per source / 32 MiB per
  node / 4 sources). Artifact ceiling: 16 MiB per keep (~43 s of 48 kHz stereo
  f32). Job limits: 48 active, 128 remembered, 512 MiB daemon RAM take pool.
- **PCM keeps:** Enabled by default unless `--hold-pcm-keep` is passed. A keep
  produces native-format `audio/wav` with a trailing `KJPC` v2 JSON manifest
  chunk in daemon RAM and uses the `pull-v1` path above; PCM must parse as
  WAV with a `pcm-wav` manifest. No staging path, SFTP upload, or VFS write
  is involved.
- **`kj audio snapshot`:** Reuses the `pull-v1` keep path for each part of one
  kernel-clock window across `--all` or selected `--node`/`--source` (bounded
  part count and wait). Partial snapshots are explicit: the manifest records
  `parts` (CAS hashes), `pending` (failed pulls, protocol errors, or timeouts
  with job id/state/error), and `skipped` (pre-ready or coverage/config
  refusals with reason). The pointer summary names pending jobs for
  `kj audio keep-status`. If there are no parts and no pending entries the
  command refuses without writing a manifest or pointer; the pointer block
  stays in the caller's own context.
- **`kj audio notes`:** Read-only transcription of the last 1–256 beats from a
  MIDI source (`midi_window` cap: 120 s, 4096 events, 64 KiB) into ABC + feel
  line for a musician tick (`KJ_LISTEN_INPUT` / `KJ_LISTEN_INPUT_SOURCE`). Uses
  `kj transport clock modeled` when following an external clock.
- **Timing & error accounting:** Clock model fits ±200 ppm; blocks > 5 ms
  early invalidate coverage; late bursts coalesce over 50 ms. Output error
  callbacks count and rate-limit logs (1/5 s). CAS publication precedes
  release; `keep-status` reports protection and failure state.
