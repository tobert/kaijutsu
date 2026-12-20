# Eurorack listening experiment

One 15–30 s take that aligns KeyStep Pro MIDI with rack PCM on the kernel
clock, separates MIDI clock from notes, and compares the clock and notes with
an independent Beat This! analysis of the PCM. It uses only existing
mechanisms: `kj audio devices`, `kj audio snapshot`, CAS artifacts, and
`kj audio beats`. `contrib/listening_lab_rehearsal.py` exercises the alignment
arithmetic offline with stdlib Python and JSON-only synthetic fixtures.

## Take the aligned window

Run from a joined context with the `house` grant if needed: `kj audio snapshot`
is a `write` house verb, refuses a bare call when neither `--node` nor
`--source` is given, and writes only into the caller's context.

1. Inspect the node that carries both sources (or both nodes if the KeyStep USB
   port and rack capture are on different hosts):

   ```
   kj --json audio devices --node 'audio/rack.example'
   ```

   Read the MIDI `sources` (`address`, `generation`, `listening`,
   `retained_events`, `covered_seconds`, `lost`) and the `pcm` object (`state`,
   `keep_available`, `sources` with `address`/`source`, `format`, `generation`,
   `covered_seconds`, `max_keep_seconds`, loss counters). Both sources need at
   least `last + ago` of complete coverage with no loss; PCM needs
   `keep_available: true` and enough `max_keep_seconds` for the chosen window.
   A 20 s window fits one PCM artifact at 48 kHz stereo f32 (the 16 MiB artifact
   cap allows about 43 s), but a wide/high-rate format can force multiple
   consecutive PCM parts. Check the actual format before assuming one part.

2. Take one 20 s window ending 2 s ago so live read-head edges and the
   snapshot's 500 ms oldest-edge margin do not trim it:

   ```
   kj --json audio snapshot \
     --node 'audio/rack.example' \
     --source '<keystep-midi-address>' \
     --source 'pcm:rack:0' \
     --last 20s --ago 2s
   ```

   If the two sources are on different nodes, repeat `--node` and include both
   `--source` addresses; one snapshot still sends the same absolute kernel-time
   window to every source. Keep the returned JSON, especially `manifest` and
   `parts`. A source that holds less is trimmed, so use `kept_start_epoch_ns`,
   `kept_end_epoch_ns`, and each part's `start_epoch_ns`/`end_epoch_ns` for the
   actual overlap. `pending` must be empty before analysis; a part still
   uploading has a `job` id for `kj audio keep-status <job>`.

3. Fetch the manifest and part objects into a scratch host directory:

   ```
   kj cas get --out '/work/listening-lab/snapshot.json' '<manifest-hash>'
   kj cas get --out '/work/listening-lab/midi.json' '<midi-part-hash>'
   kj cas get --out '/work/listening-lab/pcm.wav' '<pcm-part-hash>'
   ```

   The snapshot MIME is `application/vnd.kaijutsu.audio-snapshot+json`; a MIDI
   part is `application/vnd.kaijutsu.midi-history+json`; a PCM part is
   `audio/wav` with a trailing `KJPC` JSON manifest chunk.

## Read the artifacts

### Snapshot manifest (v1)

Check `v == 1`, `kind == "audio-snapshot"`, one MIDI part and one or more PCM
parts for the chosen sources, no relevant `skipped` entry, and no `pending`.
Parts carry `node`, `source`, `label`, `generation`, `start_epoch_ns`,
`end_epoch_ns`, `hash`, `mime`, and `bytes`.

### MIDI history artifact (v1)

Top level: `v == 1`, `kind == "midi-history"`, `node`, `instance`,
`window_start_ns`, `window_end_ns`, `clock`, and `window`. `window` holds
`source`, `generation`, `seconds`, `start_elapsed_ns`, `end_elapsed_ns`,
`wallclock_anchor`, `event_elapsed_ns`, and `events`. Each event is
`{epoch_ns, source, bytes}` with raw MIDI bytes. `event_elapsed_ns` is the
local monotonic capture time relative to the source start and defines order;
`epoch_ns` is the kernel-clock receipt stamp used for cross-source alignment.
Local monotonic stamps never reorder a backward wall-clock step; check
`event_elapsed_ns` is nondecreasing and report any `epoch_ns` step.

Retained history keeps realtime MIDI: the MIDI capture loop sends every decoded
message, including `F8` clock and transport, into history. (`keep_at_ingest`'s
filter applies to recording batches, not this retrospective history.) Separate
raw status bytes before analysis:

- `F8`: timing clock, 24 pulses per quarter note. This is the clock train.
- `FA`/`FB`/`FC`/`F2`: transport start/continue/stop and song position.
- `9n` with nonzero velocity: note on; `8n` or `9n` with zero velocity: note
  off. Channel is `(status & 0x0f) + 1` (1–16); KeyStep's documented track
  channels 11–14 are a draft, so derive channels from the captured bytes.
- `Bn` CC, `En` pitch bend, `An` poly pressure, `Dn` channel pressure, `Cn`
  program change, `F0`/`F7` SysEx, and other realtime bytes are not clock or
  notes.

If there are no `F8` events, do not invent a clock: report that the take has no
MIDI clock and analyze notes/Beat This! alone.

### PCM manifest (v2, trailing `KJPC` chunk)

Parse the RIFF chunks to the trailing `KJPC` JSON chunk (at most 4096 bytes).
Check `v == 2`, `kind == "pcm-wav"`, `mime == "audio/wav"`, `source`,
`format {sample_rate, channels, sample_format}`, `window_start_frame`,
`window_end_frame`, `frames == window_end_frame - window_start_frame`,
`window_start_ns`, `window_end_ns`, `anchor_epoch_ns`, `time_map`, `clock`,
`gaps`, `stream_gaps`, `stream_lost_frames`, `stream_lost_frames_estimated`,
and `stream_loss_unknown`. Treat nonzero gaps/loss counters as a broken take.

`time_map` is `{sample_rate, anchor: {frame, epoch_ns}, drift_ppb}` with
`drift_ppb` within ±1,000,000 ppb (±1000 ppm). It maps a sample frame to kernel
time with the same integer floor formula as the daemon:

```
epoch(frame) = anchor.epoch_ns
             + floor((frame - anchor.frame) * 1e18
                     / (sample_rate * (1e9 + drift_ppb)))
```

For frames before the anchor subtract the floor from `anchor.epoch_ns`
(saturating at zero). The manifest's own `window_start_ns`/`window_end_ns` are
computed from this map; the snapshot part's requested window may differ by at
most one frame. Always map PCM frames and Beat This! times through `time_map`,
not `window_start_ns + seconds * 1e9`: `drift_ppb` matters (25 ppm over 20 s is
0.49 ms).

### Beat This! on the rack PCM

Run the existing offline analyzer on the host path of the extracted WAV:

```
kj --json audio beats '/work/listening-lab/pcm.wav'
```

Its data is `{file, model, bpm, beats, downbeats}`. `model` is `beat_this` or
`beat_this_small` and must be reported. `bpm` can octave-flip between 60/120/240
on a short clip, so compare median inter-beat intervals as well. `beats` and
`downbeats` are seconds relative to the extracted WAV's t = 0. Map each beat:

```
frame = window_start_frame + round(beat_seconds * sample_rate)
epoch = epoch_ns_at_frame(time_map, frame)
```

Flag or discard beats outside `[window_start_frame, window_end_frame]`. Map
downbeats the same way; Beat This! downbeats are not directly comparable to
KeyStep Start without assuming a meter (4/4 is an assumption, not something
MIDI clock carries).

## Analysis and comparison

1. **Fit the MIDI clock.** Order `F8` pulses by `event_elapsed_ns`, take the
   median interval, assign integer pulse indices (allowing a missing pulse to
   jump an index), and least-squares fit time against index from `epoch_ns`.
   Report pulses, missed pulses, slope (ns/pulse), `BPM = 60e9 / (24 * slope)`,
   residual RMS/max, and any `epoch_ns` nonmonotonic warning. If `FA` Start is
   inside the window, anchor beat 0 to its `epoch_ns` and report the nearest
   clock-pulse offset; if Start is absent, phase modulo 24 pulses is arbitrary,
   so report tempo/period and label phase as unanchored.

2. **Keep notes separate.** List note onsets with channel, note number, velocity,
   and kernel `epoch_ns`; pair note-offs for durations. Do not include `F8`,
   transport, CC, or pitch bend in the clock fit or note list.

3. **Map Beat This! independently.** Map `beats` through the PCM `time_map` as
   above. Report the common overlap of the MIDI and PCM part windows, and
   compare inside it (also report an interior-only summary excluding about
   0.5 s at clip edges, where beat trackers are least certain).

4. **Compare.** Produce these concrete numbers:
   - MIDI clock BPM/period and residual; Beat This! median inter-beat interval
     and BPM; `model` used.
   - Beat This! beat minus nearest MIDI clock beat: signed median, MAD, mean
     absolute, and max in milliseconds; count of matched beats.
   - Each MIDI note onset minus nearest MIDI clock beat (played timing) and
     minus nearest mapped Beat This! beat, with counts inside ±10 ms and
     ±25 ms and the per-channel/per-note spread.
   - Both artifacts' `clock` snapshots: `offset_ns`, `uncertainty_ns`,
     `samples`, `dialed_in`, `sampled_at_epoch_ns`. If both sources share a
     node, the applied offset cancels in alignment; if they are on different
     nodes, combine their uncertainties and flag an un-dialed or >5 ms
     uncertainty take. Do not re-apply `offset_ns` to `epoch_ns` or
     `time_map`; those fields are already kernel-domain.

## Offline synthetic rehearsal

`contrib/listening_lab_rehearsal.py` uses only the Python standard library. It
builds JSON in the formats above (no WAV or audio bytes, no device or network
access, no build), emits a 20 s synthetic snapshot at 120 BPM with 943 `F8`
pulses, one `FA` Start, 16 note onsets on channels 11/12 (4 ms after the clock
beat), CC and pitch bend, and a Beat This! result 12 ms late with one missing
beat that is expressed relative to the WAV. The PCM manifest uses 48 kHz stereo
f32, +25,000 ppb drift, and `frames = 960024` for the 20 s window.

Run it from the worktree:

```
python3 contrib/listening_lab_rehearsal.py
# optional JSON-only fixtures/report:
python3 contrib/listening_lab_rehearsal.py --emit /work/listening-lab/rehearsal
```

The checks assert clock/note separation, 120 BPM clock fit, drift-aware frame
mapping, and the expected signed residuals. The rehearsal is deliberately
limited to single-part JSON geometry; it does not decode WAV, parse `KJPC`, run
Beat This!, or touch hardware.

## Unknowns to check on the live take

- **Beat models present?** `kj audio beats` needs
  `mel_spectrogram.onnx` and either `beat_this.onnx` or `beat_this_small.onnx`
  under `~/.local/share/kaijutsu/models/beat-this/`; do not download without
  approval.
- **Trailing `KJPC` chunk and WAV decode.** It is untested here whether the
  symphonia WAV decoder accepts the kept WAV with the trailing `KJPC` chunk. If
  `kj audio beats` rejects it, trim to the RIFF data chunk in a temporary WAV
  with the same samples and record that adjustment.
- **KeyStep clock truth.** The profile's `clock_out_ppqn: 24`,
  `tempo_bpm: 120`, and internal clock source are drafted, not pulled; read
  tempo/PPQN from the captured `F8` train. Press Start before or inside the
  take if a beat-0 phase is needed; otherwise phase is unanchored.
- **KeyStep channels and clock source.** Bench-observed track channels 11–14
  may differ; derive them from the capture. Check whether notes and clock appear
  on the same port and whether transport starts are included.
- **PCM format and part count.** A 20 s take is one part only when
  `max_keep_seconds >= 21`; wider/higher-rate formats split into consecutive
  parts that need per-part manifests/time maps. The rehearsal covers one part.
- **Audio/MIDI latency.** The USB PCM capture has an inferred, uncompensated
  constant residual of about 1–2 ms against MIDI; rack synth/module attack and
  effects add real audio latency that the Beat This! versus MIDI residual will
  include. Loopback measurement is still needed to separate transport/capture
  skew from musical latency.
- **Clock dial-in and node placement.** If KeyStep and PCM are on different
  nodes, check each artifact's `clock.dialed_in` and `uncertainty_ns`; an
  un-dialed node makes the alignment only as good as its uncertainty. Same-node
  offset cancels.
- **Short-clip Beat This! behavior.** A 20 s clip gives about 40 beats at
  120 BPM; boundary beats and octave ambiguity in `bpm` are possible. Compare
  median intervals and interior residuals, and report full versus small model.
- **No meter from MIDI clock.** `FA` Start and `F8` pulses do not carry a time
  signature; Beat This! downbeats need an explicit meter assumption to compare
  with KeyStep beats.
