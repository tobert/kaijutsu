# Audio and MIDI hardware I/O

Kaijutsu keeps kernel coordination, model execution, and hardware timing separate.

## Separation of concerns

- **Kernel (`kaijutsu-kernel`):** Owns timing, score tracks, `hyoushigi` anticipation, and state persistence. It does not link audio drivers or hardware FFI libraries.
- **Audio daemon (`kaijutsu-audio-daemon` / `audiod`):** Companion process owning ALSA/PipeWire PCM streams, audio buffers, and physical MIDI I/O. The kernel and `audiod` communicate over structured IPC.

## Audio daemon and nodes

- **Node registration:** Audio and MIDI interfaces register with `audiod` at startup, advertising capabilities, channel counts, and sample rates.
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
