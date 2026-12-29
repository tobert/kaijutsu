@0xb44810e8184360d5;

using Common = import "/common.capnp";

# Kaijutsu Audio Rig RPC Schema (Protocol v2)
# Carried exclusively on the `kaijutsu-audio` SSH subsystem. Handshake
# requires `KeyRole::Audio` or `KeyRole::User` matching a verified live
# `audio/<host>` rig daemon identity — never passive `listen` or context join.

struct CommitCaptureOutcome {
  union {
    ok @0 :Common.BlockId;
    refused @1 :Common.Refusal;
  }
}

# ── Timing, cues, and MIDI presence ────────────────────────────────────────

struct RenderCue {
  mime @0 :Text;          # audio/wav, audio/midi, text/vnd.abc, ...
  leadNanos @1 :UInt64;   # Relative schedule lead; sink fires at receipt+lead.
  union {
    inline @2 :Data;
    casHash @3 :Text;
  }
  epochNs @4 :UInt64;     # Sender wallclock at emission; 0 = unstamped.
  onsetBeat @5 :Float64;
  hasOnsetBeat @6 :Bool;
}

struct BeatRef {
  beat @0 :Float64;
  tempoBps @1 :Float64;
  epochNs @2 :UInt64;     # Sender wallclock at emission; 0 = unstamped.
}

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
  # Closed action set: inventory, keep, keep_status, keep_retry, keep_cancel,
  # keep_release. `params` and `result` are JSON bytes.
  request @0 (action :Text, params :Data) -> (result :Data);
}

interface AudioEvents {
  # Musical-time lane: missed cues are dropped on purpose rather than replayed.
  onRenderCue @0 (contextId :Data, cue :RenderCue, subSeq :UInt64);
  onBeatSync @1 (contextId :Data, beatRef :BeatRef, subSeq :UInt64);
  # Bounded MIDI request/reply directed to the sink holding `portOrDevice`.
  exchange @2 (portOrDevice :Text, payload :Data, replyMatch :Data, timeoutMs :UInt32)
      -> (reply :Data);
}

# ── Handshake & Audio capability ───────────────────────────────────────────

interface AudioWorld {
  whoami @0 () -> (identity :Common.Identity);

  # Exact AUDIO_WIRE_VERSION match required; mismatch returns both versions.
  bindAudio @1 (trace :Common.TraceContext, wireVersion :UInt32)
      -> (audio :Audio, kernelId :Data, wireVersion :UInt32);
}

interface Audio {
  # Next free ordinal: 10.

  ping @0 (trace :Common.TraceContext)
      -> (kernelId :Data, serverTimeMs :UInt64, serverTimeNs :UInt64);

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
}
