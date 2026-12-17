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
