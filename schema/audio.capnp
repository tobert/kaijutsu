@0xb44810e8184360d5;

using Common = import "/common.capnp";

# Kaijutsu Audio Rig RPC Schema
# Carried exclusively on the `kaijutsu-audio` SSH subsystem. Handshake
# requires the `KeyRole::Audio` key of a live `audio/<host>` character.

struct CommitCaptureOutcome {
  union {
    ok @0 :Common.BlockId;
    refused @1 :Common.Refusal;
  }
}

# ── Timing, cues, and MIDI presence ────────────────────────────────────────
# `RenderCue` and `BeatRef` live in `common.capnp` so `AudioEvents` and passive
# read-only UI `BlockEvents` share the exact wire structs.

struct MidiPortFact {
  name @0 :Text;
  address @1 :Text;
}

struct MidiProfileEntry {
  name @0 :Text;
  content @1 :Text;
}

# ── Kernel -> audio daemon callbacks ───────────────────────────────────────

interface AudioNodeCommands {
  # Closed action set: inventory, midi_window, keep, keep_status, keep_retry,
  # keep_cancel, keep_release, keep_read. Parameters are JSON bytes. Results
  # are JSON bytes except keep_read, which returns at most 256 KiB of raw data.
  request @0 (action :Text, params :Data) -> (result :Data);
}

interface AudioEvents {
  # Musical-time lane: missed cues are dropped on purpose rather than replayed.
  onRenderCue @0 (contextId :Data, cue :Common.RenderCue, subSeq :UInt64);
  onBeatSync @1 (contextId :Data, beatRef :Common.BeatRef, subSeq :UInt64);
  # Bounded MIDI request/reply directed to the sink holding `portOrDevice`.
  exchange @2 (portOrDevice :Text, payload :Data, replyMatch :Data, timeoutMs :UInt32)
      -> (reply :Data);
}

# ── Handshake & Audio capability ───────────────────────────────────────────

interface AudioWorld {
  whoami @0 () -> (identity :Common.Identity);

  # Refuses a different protocol major (schema/README.md).
  bindAudio @1 (trace :Common.TraceContext, protocolMajor :UInt32)
      -> (audio :Audio, kernelId :Data);
}

interface AudioCasReader {
  # Bound to the calling audio connection and the digest admitted by openCas.
  # A successful read returns exactly length bytes. Length is 1..256 KiB
  # and the range must fit within the size reported at open.
  read @0 (offset :UInt64, length :UInt32, trace :Common.TraceContext)
      -> (data :Data, error :Common.VfsErrorKind);
}

interface Audio {
  # Next free ordinal: 11.

  ping @0 (trace :Common.TraceContext)
      -> (kernelId :Data, serverTimeNs :UInt64);

  listTracks @1 (trace :Common.TraceContext) -> (tracks :List(Common.TrackInfo));

  commitCapture @2 (contextId :Data, mime :Text, payload :Data, casHash :Text, trace :Common.TraceContext)
      -> (outcome :CommitCaptureOutcome);

  reportClockEstimate @3 (contextId :Data, beat :Float64, tempoBps :Float64, epochNs :UInt64, source :Text, trace :Common.TraceContext) -> ();

  reportMidiPresence @4 (device :Text, present :Bool, backend :Text, ports :List(MidiPortFact), epochNs :UInt64, trace :Common.TraceContext, sinkHost :Text) -> ();

  reportAudioInventory @5 (node :Text, revision :UInt64, observedEpochNs :UInt64, report :Data) -> ();

  attachAudioNode @6 (node :Text, instance :Text, commands :AudioNodeCommands)
      -> (info :Common.PeerInfo);

  subscribeAudioEvents @7 (callback :AudioEvents, instance :Text);

  # Read-only audio config and CAS reads for audio rigs without `kaijutsu-ui`.
  # Restricted strictly to `/config/midi/**`, `/config/client/*/audio.toml`,
  # `/config/client/*/metronome.toml`, and `/v/cas/**`.
  readAudioConfig @8 (path :Text, trace :Common.TraceContext)
      -> (data :Data, error :Common.VfsErrorKind);

  listMidiProfiles @9 (trace :Common.TraceContext)
      -> (profiles :List(MidiProfileEntry));

  # Exact canonical CAS digest, not a path. On success the size and reader
  # name one immutable object. The read decision is audited before opening;
  # the reader checks live standing and grants on every continuation.
  openCas @10 (hash :Text, trace :Common.TraceContext)
      -> (reader :AudioCasReader, size :UInt64, error :Common.VfsErrorKind);
}
