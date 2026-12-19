# Audio and MIDI hardware I/O

Kaijutsu keeps kernel coordination, model execution, and hardware timing separate.

## Separation of concerns

- **Kernel (`kaijutsu-kernel`):** Owns timing, score tracks, `hyoushigi` anticipation, and state persistence. It does not link audio drivers or hardware FFI libraries.
- **Audio daemon (`kaijutsu-audio-daemon` / `audiod`):** Companion process owning ALSA/PipeWire PCM streams, audio buffers, and physical MIDI I/O. The kernel and `audiod` communicate over structured IPC.

## Audio daemon and nodes

- **Node registration:** Audio and MIDI interfaces register with `audiod` at startup, advertising capabilities, channel counts, and sample rates.
- **Node identity:** `audiod` attaches to the kernel with `attachAudioNode(node, instance, commands)`. `node` is `audio/<host>` (a non-empty host of one path segment: not `.`, `..`, or anything with whitespace) and must equal the name of a live character the connection authenticated as. The daemon's key carries the identity (`kaijutsu-server add-key <key> --as audio/<host>`); its SSH username does not. `kaijutsu-audiod` derives its node from the hostname, so an install whose identity differs from `audio/<hostname>` (`contrib/install-audiod.py --identity`, which becomes audiod's `--user`) is refused at startup. `reportAudioInventory` applies the same check. A new instance of a node by the same principal replaces older ones (a restarted daemon with a half-open connection), the same instance reconnecting replaces its own entry, and a stale connection's teardown never detaches a newer attach. `audio/` nicks cannot be taken through `attachPeer`.
- **Kernel requests:** `commands` is an `AudioNodeCommands` capability only kernel code calls, for a closed action set: `inventory`, `keep`, `keep_status`, `keep_retry`, `keep_cancel`, `keep_release`. No client method forwards a request to a node, and every send re-checks that the instance belongs to the selected node and its live character. An older `audiod` attaches through `attachPeer`, which the kernel refuses for an `audio/` nick, so it stops at startup. An older kernel lacks `attachAudioNode`, and the new `audiod` stops at startup saying so.
- **Clock offset tracking:** `audiod` tracks clock drift and offset against the kernel timebase and applies small adjustments to avoid buffer underruns and overruns.
- **Pinned buffer pools:** Audio buffer memory is pre-allocated and pinned so real-time audio callbacks do not allocate.
- **`kj audio`:** Inspects audio node status, routing graphs, buffer latencies, and device health.

## Devices: discovery, policy and supervision

Devices come and go while `kaijutsu-audiod` runs: a rack switched off at night,
a cable moved, a card renumbered by a replug. The daemon follows them without a
restart.

- **Discovery.** Every 0.5 s the daemon reads `/proc/asound/cards` and
  `/proc/asound/pcm`. Reading them opens no device. A device's key is
  `<card id>:<device>` (`bluebox:0`), which survives renumbering; the card's
  current index is looked up at each open. `kaijutsu-audiod --list-devices`
  prints the keys.
- **Policy.** `audio.toml` is read from the kernel's client config,
  `/config/client/<host>/audio.toml` first, then
  `/config/client/default/audio.toml`, every 5 s, so an edit applies within
  seconds. A layer the VFS reports missing is skipped; without either file
  the built-in defaults apply. A file that does not parse, or a read that
  fails any other way, is refused and the policy in force stays (or stays
  pending), so a kernel hiccup never swaps a configured rig for the defaults.
  Nothing opens until the first read, so an excluded device is never opened
  briefly at start.

  ```toml
  [pcm.inputs]
  include = ["usb-audio"]   # default: USB audio cards; ["*"] for all
  exclude = []              # wins over include

  [pcm.output]
  prefer = ["bluebox", "system"]   # first present wins; default ["system"]
  exclude = []

  [midi]
  exclude = []              # client or port name patterns

  [retention]               # how far back the in-RAM history reaches
  midi_minutes = 10         # default 10, at most 60
  pcm_minutes = 5           # default 5, at most 30; about 23 MB a minute
                            # for each 48 kHz stereo input
  ```

  A pattern is a case-insensitive substring of the key, card id, driver
  (`usb-audio`, `hda-intel`), card name, long name or device name; `*` matches
  all. `system` in `prefer` is the system default output (PipeWire, Pulse or
  ALSA `default`). When no `prefer` entry is present, nothing sounds. Onboard
  codecs are not inputs by default: the desktop's sound server usually owns
  them, and capture would take the desk microphone.
  `--output`, `--music-input` and `--no-music-input` pin the output or the
  inputs for one process in place of the file's selection for that
  direction, its exclusions included, so the file cannot silently veto a
  pin; `--exclude` adds exclusions for PCM and MIDI alike. Excluding `*` or
  `system` also rules out the system output.
- **Retention.** audiod captures all the time into RAM and saves nothing
  until asked, so an idle rack costs no storage. The history reaches back
  `retention` minutes. A change applies at once and keeps what is held: the
  rings are resized in place, and a smaller budget evicts the oldest frames. The PCM byte budget is sized for
  a 48 kHz stereo f32 input with a tenth spare, per input slot (4).
- **MIDI.** The MIDI listener already follows ports as they appear and leave
  (announce events, plus a rescan every 2 s). An excluded port is not
  listened to, reported or routed; a port excluded while subscribed is let go
  at the next rescan. The listener subscribes before the policy's first read,
  so an excluded port can be heard for up to 2 s at start.
- **Supervision.** The daemon opens each wanted input that is present, and
  retries a refused open after 0.5 s, doubling to 10 s. An input whose stream
  errors, or that delivers no frames for 3 s, is closed and reopened as a new
  generation. The backoff starts over only after a device has stayed open for
  10 s, so one that opens and dies at once is retried less and less often.
  Opens never block the supervisor: each runs on its device's own thread and
  is polled every pass, so one slow USB device cannot hold up the others. An
  open that takes over 5 s is abandoned and retried. An input that has been
  reopened 3 times without delivering a single frame is reported `wedged`,
  with an error saying to power-cycle the device, and keeps being retried at
  the capped backoff. A failed read of the listing changes nothing that is
  open. An input that vanishes from the listing or that the policy drops
  is closed at once; its retained history stays until its slot is needed. The
  output is opened on a short-lived thread at normal priority, so neither a
  slow open nor a real-time cpal worker can stall the scheduler. A lost output
  drops its pending and sounding cues, because they would be late on the next
  stream, and is reopened with the same backoff. Cues that come due with no
  output open are dropped and counted. The DJ, MIDI and inputs keep running
  through any of this.
- **Native config.** A USB card's own rates come from
  `/proc/asound/card<N>/stream<D>` (read, never opened). Each direction runs
  at 48 kHz when the hardware offers it, else at its native rate nearest 48
  kHz; with no stream file (onboard codecs) audiod asks for 48 kHz. Streams
  open through `plughw` in f32 or i16 at the default channel count (at most
  8), so ALSA converts only the sample format, never the rate. Rack gear
  commonly runs at 48 kHz natively; the bluebox plays only 48 kHz files.
  audiod stays close to the hardware; converting cue media belongs in the
  kernel (see `docs/issues.md`).
- **Playback before capture, per card.** When the chosen output is on the
  same card as an input, the input opens only after the output is open,
  and is closed before the output (re)opens: the scheduler waits until the
  supervisor reports the card clear. Tested on the bluebox, 2026-12-19:
  starting playback while capture ran wedged capture until a power cycle at
  44.1 kHz and dropped the box off USB at 48 kHz; capture started during
  playback, and playback stopping during capture, were fine. Inputs on
  other cards are not held. The output state `waiting` means the card is
  not clear yet, and such an input reports `waiting for output`, with the
  output's error if it is failing to open: an input on a card whose output
  never opens stays closed, because starting that output later would kill
  it. The `system` output is not ordered: it may reach any card through the
  sound server, which then owns the card anyway.
- **Inventory.** `kj audio devices` includes `devices`: the policy's source
  (`pending`, `default` or the config path) and any refusal, each device
  present with its key, driver, directions, input verdict (`included by
  'usb-audio'`, `excluded by 'hdmi'`, `not included`) and, when wanted,
  `input_state` (`open`, `opening`, `retrying`, `waiting for output`,
  `wedged`) with attempts and the last error, and `output` with `state`
  (`none`, `waiting`, `opening`, `open`, `retrying`), the open stream's
  `format` (`sample_rate`, `channels`, `sample_format`),
  `device`, `opens`, `attempts`, `error` and `dropped_cues`.

## PCM samples and clips

- **`audio/wav` over CAS:** Rendered audio payloads use `audio/wav`, passed across the MIME-keyed cue seam as CAS content hashes.
- **CAS pre-fetch:** Audio nodes pre-fetch CAS blocks before target playback ticks so disk and network I/O stay off the audio critical path.
- **`kj play`:** Triggers synchronous audio clip playback across tracks, binding score ticks to `audiod` playback queues.

## MIDI devices and profiles

- **Device profiles (`/config/midi/`):** Declarative profiles for hardware controllers, synthesizers, and virtual ports.
- **Port roles:** Profiles assign port roles (clock master, performance keyboard, control surface, synth output) for automatic routing on discovery.
- **`kj midi`:** Inspects MIDI connections, routing patches, monitor streams, and profile bindings.

## Audio inference and model placement

- **Real-time bounds:** Audio synthesis and low-latency MIDI run with dedicated CPU affinity and bounded callback work.
- **Async producers:** Neural audio and speech models stay off the real-time audio callback thread. They run as async producers behind `hyoushigi` anticipation, using lead-time estimates and CAS caching to meet hardware DAC deadlines.

## Retained MIDI and PCM keep

`kaijutsu-audiod` can retain a bounded rolling history per input and publish a
requested window to kernel CAS on explicit `kj audio keep` only. Inputs are
those the device policy selects (USB audio by default), no automatic upload or
disk recording happens, and keep is a
`write` house verb governed by the caller's existing `house` grant and shell
gate. Workers without `house` are refused even on direct dispatch.

### Snapshots

`kj audio snapshot` keeps one moment from every retained source as a single
take, so "keep what I played a minute ago" is one command:

```
kj audio snapshot                      # the last 2 min from every node and source
kj audio snapshot --last 90s --ago 30s # 90 s ending 30 s ago
kj audio snapshot --node audio/spaceghost --source pcm:bluebox:0 --last 5m
```

The kernel picks one window on its own clock and sends that absolute window to
every source, so the MIDI and the audio of a take line up. A source that holds
less than the window is kept from its oldest retained moment; one that holds
none of it, or a `--source` that matches nothing, is listed as skipped. Every part is requested at once, so each
source is cut before its history moves on, then uploaded and verified like any
keep. A PCM window longer than one 16 MiB artifact holds (about 43 s of 48 kHz
stereo f32) is kept as consecutive parts that meet on the same frame: both
ends of a part are counted back from the read head at the input's fitted
rate. One snapshot takes at most 32 parts. Each part enters CAS in its original
format, and its WAV manifest gives that part's own window. A part that fails
is cancelled, releasing the node's RAM; one still uploading after 120 s is
listed as pending with its keep job id and lands in CAS when done. A manifest
(`application/vnd.kaijutsu.audio-snapshot+json`) naming the requested and kept
windows, every part's node, source, window and hash, and anything pending or
skipped goes to CAS, and a pointer block (role asset) with the same summary lands in the
requesting context, or in `--into`. A snapshot is a `write` house verb like
keep, needs a joined context, and its parts count against the keep job limits
(48 active, 128 remembered) and the daemon's RAM take pool (512 MiB).

`kj audio devices --node '<node>'` reports MIDI `sources` and a `pcm` object
with `state`, `export_scope`, `keep_available`, supported formats,
retention/byte budgets and per-source `format`, `generation`,
`covered_seconds`, `max_keep_seconds`, loss counters and errors. MIDI keeps
upload JSON (`application/vnd.kaijutsu.midi-history+json`). PCM keeps
upload an original-rate, original-channel/sample-format WAV (`audio/wav`) with
a trailing `KJPC` JSON manifest chunk carrying window frames, start/end epoch,
time map (manifest version 2 adds the fitted `drift_ppb`), clock snapshot and
loss counters; 16 MiB is the whole artifact limit,
so a format that cannot fit the requested duration is refused with its
supported maximum rather than truncated (10 s of 48 kHz stereo f32 is about
3.8 MB). A keep request reaches a node only through the kernel's
`AudioNodeCommands` capability, sent by the house-gated `kj audio keep`; the
generic peer invoke that once bypassed the CLI gates was retired with wire 5.
The kernel refuses a keep with no joined context (which would skip the house
gate), fixes the artifact's MIME from the source when it creates the job
(`pcm:` is `audio/wav`, else MIDI history), refuses a WAV reply that omits or
changes it (only legacy MIDI replies may omit it), and verifies length and
hash before CAS. A node started with `--hold-pcm-keep` refuses PCM keeps
(`keep_available: false`) before reserving or staging. Peer acknowledgement errors remain ambiguous: lost replies,
transport/decode failures and refusal strings all preserve the reserved
staging/job for status reconciliation or explicit cancellation, preserving
existing MIDI recovery behavior.

PCM inputs follow the device policy above; each is retained under
`pcm:<key>` (`pcm:bluebox:0`). The default input device is never used. The daemon
uses the device's default input config only when its sample format is `i16` or
`f32` and its rate/channels fit 8 kHz–192 kHz / 1–8 channels; anything else
fails explicitly. The callback copies into a preallocated 16 × 64 KiB queue and
counts overflow; the owner worker holds locks, decodes samples, updates bounded
history (60 s, 16 MiB/source, 32 MiB/node, 4 sources) and performs IO.

Each PCM source reports `state`, `idle_ms` and, for a fault, `error`. The
worker judges delivery from the time it drained the last block (never in the
device callback), so a stream that is RUNNING with a frozen hardware pointer
no longer looks healthy:

- `starting`: no block yet, under 2 s since the stream started playing.
- `flowing`: a block arrived within the last 1 s (the `STALE_HEAD` bound).
- `no_first_frame`: no block 2 s after start; `error` says so.
- `stalled`: blocks arrived before, none for over 1 s; `error` is
  `no frames for N ms`.
- `stopped`: the watch ended (device error or shutdown); `error` carries why.

A block counts as delivered when the worker drains it, even if the history then
rejects it; rejected or dropped blocks show in `lost`, `gaps` and the logs, not
in `state`. `idle_ms` is the time since the last block (since start when none arrived).
The first `error` of any source rolls up into `pcm.error`. The device
supervisor reopens a source `stopped` by an error, or `no_first_frame` or
`stalled` for 3 s, as a new generation; `lost` and `gaps` still count only
what the queue and clock model observed. Each
transition into `no_first_frame` or `stalled` logs one ERROR line, and a return
to `flowing` logs one INFO line. Example source entry:

```json
{"address":"pcm:bluebox:0","listening":true,"state":"stalled",
 "idle_ms":49197,"head_age_ms":49197,"covered_seconds":0.02,"lost":0,"gaps":0,
 "error":"no frames for 49197 ms"}
```

Stream-error callbacks only count. cpal calls the output error callback on
every failed poll (a USB disconnect gave 12-23k lines in a second), so the
callback counts, keeps the first error and sets the failed flag; the owning
thread logs one ERROR with the first error's text, then at most one WARN count
per 5 s, and a final count when it drops the failed stream to reopen it. The
input error callback does the same and its text is now in the stop reason.
Repeating per-block rejections, queue overruns and failed inventory snapshots log the first
occurrence, then once per 5 s with `held_back`, the count withheld.

Each block's capture time comes from cpal's stamp, not its receipt. cpal
reports `callback = htstamp − trigger` and `capture = callback − delay` on
its timestamp clock: MONOTONIC_RAW, or MONOTONIC if the driver refused RAW
(cpal does not say which), or wakeup time on MONOTONIC on cpal's fallback
path. The callback reads RAW, then `Instant`; `receipt − callback` on the
stamp clock is the trigger plus status-to-receipt latency, so its minimum
(over pairs of consecutive blocks, so one bogus stamp cannot move it) is the
trigger estimate, and capture is that plus `capture`, moved to
MONOTONIC by the paired reads. Receipt latency after cpal's status read
therefore does not move capture time. The stamp clock is the one whose
per-second floors of `receipt − callback` stay level (common latency steps
over 0.25 ms taken out); inventory reports it as `stamp_clock`:
`monotonic_raw` (hardware path), `monotonic_or_fallback` (hardware stamps
on MONOTONIC, or the fallback, whose capture time still includes receipt
latency; the two cannot be told apart), or `ambiguous` (no slew separates
the clocks, or both moved). The mapping runs on the last clock singled
out, else RAW; if the clock is ambiguous and the two candidate mappings
disagree by over 1 ms, timing is unverified and keep refuses with that
reason, and switching the mapping to the other clock while they disagree
that much is a gap.
`callback` moving backward means cpal re-triggered the stream and counts as
loss. A delay that is inverted or over 1 s counts as loss. A backward step
of cpal's absolute stamps shorter than a period is now a timing step: a gap
if over 5 ms, absorbed below. The history is frame-oriented. Per
watch, a clock model fits the device rate against the local clock (each
second's earliest observation, ±200 ppm bound) and maps frames to time.
Against that model:
- A block more than 5 ms early is a backward jump and invalidates coverage.
  This holds across frame jumps. After loss, with no model, a block more
  than 5 ms before the last committed end is a backward jump. Observations
  within 5 ms of the model may arrive out of order; with short periods,
  receipt jitter routinely exceeds a period.
- A block more than 5 ms late is withheld from coverage, keep and the fit.
  Later late blocks join it until the run spans 50 ms of audio and at least
  two blocks.
  - If an on-time block arrives first, the run was stalls and becomes valid,
    timed by the model.
  - If the run outlasts the window, a gap is placed before its first block
    and a new timeline starts at the run's smallest lateness.
  - Anything else counts the run as lost.
- Frame jumps, queue loss, future timestamps and stale/future heads stay
  immediate (validated before any cross-source pruning).
- A fitted rate outside the bound is reported (`drift_clamped`, `error`) and
  refuses keep.

Inventory reports `drift_ppm`. Retained bytes charge the allocated
capacities of both the segment and chunk deques independently (including spare
slots) plus sample capacities. Windows re-anchor to the current kernel clock
model at keep time using the same `ClockSnapshot` offset recorded in the
manifest (with uncertainty), so a late clock-offset sample updates the exported
mapping instead of freezing startup offset. Queue loss counters use a
full-width seqlock snapshot (no packed-field saturation; single-writer stores,
bounded callback); markers apply before the next surviving block, tail loss
only applies when the queue is still empty after a refill/overflow race,
invalidates the head even for zero-frame drops or wrapping counters, and
reports known lost frames without double-counting. Gaps, queue
overflow, stale heads and changed generations invalidate coverage and are
refused. Staging uses the existing private
`/tmp/kaijutsu-audio-<uuid>/capture.json` path. While PCM is held, production
keep jobs have the server-owned MIDI MIME; legacy daemons that omit `mime` are
accepted, while explicit WAV, malformed or contradictory MIME on ack, retry or
status is refused and blocks publication, preserving staging for reconciliation.
A blocked or cancelled job keeps a cleanup-only cancel reconciler alive (bounded
status polls with matching id and MIME validation) so `cancelling` → `cancelled`
removes staging and frees the active slot without CAS publication, release or
retry; ambiguous or unexpected replies quarantine staging and the slot instead
of deleting it. A failed or timed-out reconciler clears its active guard so a
fresh authorized owner cancel can re-arm it; duplicate cancels share one active
poller via an explicit-request handoff, and the normal worker never respawns
it automatically. The kernel verifies length and hash before placing bytes in CAS.
