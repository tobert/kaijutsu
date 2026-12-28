# Audio and MIDI hardware I/O

Kaijutsu keeps kernel coordination, model execution, and hardware timing
separate ([time.md](time.md)).

- **Kernel (`kaijutsu-kernel`):** Timing, tracks, `hyoushigi` anticipation,
  persistence, and `AudioNodeRegistry` (`crates/kaijutsu-kernel/src/audio_nodes.rs`).
  Links no audio drivers or hardware FFI.
- **Audio daemon (`kaijutsu-audio-runtime`, binary `kaijutsu-audiod`):** Owns
  ALSA/cpal PCM streams, in-RAM rolling capture histories, and physical MIDI I/O.

## Nodes, identity, and commands

- **Attach & identity:** `attachAudioNode(node, instance, commands)` requires
  `node = audio/<host>` matching the authenticated live character
  (`kaijutsu-server add-key '<key>' --as 'audio/<host>'`; `contrib/install-audiod.py --identity`).
  `audio/` nicks are refused on `attachPeer`. Stale connection teardowns never
  evict newer instances; fatal refusals stop the client with the reason
  (systemd restarts every 5 s).
- **Closed command set (`AudioNodeCommands`):** Only kernel code calls
  `inventory`, `midi_window`, `keep`, `keep_status`, `keep_retry`,
  `keep_cancel`, `keep_release`.
- **CLI surface:**
  - `kj audio`: `devices`, `notes`, `keep`, `snapshot`, `keep-status`,
    `keep-retry`, `keep-cancel`, `beats`, `render` (`listen` grants `devices`/
    `notes` and passive MIDI inventory; `render` grants offline SoundFont CAS
    render; mutations need `house`).
  - `kj midi`: `list`, `show`, `send`, `identify`, `panic` (device profiles in
    `/config/midi/devices/*.md`).
  - `kj play`: bare `kj play '<path>'` emits an immediate inline `RenderCue`
    (`lead == 0`); `--track` schedules a `Clip` cell with `PREPARE_MIME`
    prefetch. Track arming lives in `kj transport attach`.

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
- **PCM keeps:** Enabled by default unless `--hold-pcm-keep` is passed. Uploads
  native-format `audio/wav` with a trailing `KJPC` v2 JSON manifest chunk
  (frames, epochs, `drift_ppb`, `ClockSnapshot`, loss counters). Staging uses
  private `/tmp/kaijutsu-audio-<uuid>/capture.json`; kernel verifies length and
  hash before CAS commit.
- **`kj audio snapshot`:** Takes one kernel-clock window across `--all` or
  selected `--node`/`--source` (max 32 parts, 120 s timeout) and writes an
  `application/vnd.kaijutsu.audio-snapshot+json` manifest + asset pointer block
  to CAS.
- **`kj audio notes`:** Read-only transcription of the last 1–256 beats from a
  MIDI source (`midi_window` cap: 120 s, 4096 events, 64 KiB) into ABC + feel
  line for a musician tick (`KJ_LISTEN_INPUT` / `KJ_LISTEN_INPUT_SOURCE`). Uses
  `kj transport clock modeled` when following an external clock.
- **Timing & error accounting:** Clock model fits ±200 ppm; blocks > 5 ms
  early invalidate coverage; late bursts coalesce over 50 ms. Output error
  callbacks count and rate-limit logs (1/5 s). Stalled/rejected/cancelled
  keeps preserve staging for explicit reconciliation or cancellation.
