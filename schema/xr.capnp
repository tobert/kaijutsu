@0xde3fefced2144acf;

# Kaijutsu XR Headset RPC Schema (Protocol v2)
# Standalone Cap'n Proto interface carried exclusively on the `kaijutsu-xr`
# SSH subsystem. Handshake admits enrolled `KeyRole::Device` and `KeyRole::User`
# keys only.
#
# Replaces the block-stuffed `xr-cmd/1` JSON envelope with typed scene commands
# and round-trip `SceneState` inspection. Transcripts, scores, and dictation
# stay on `kaijutsu-ui`.
#
# Local headset safety rules stay enforced on the headset (docs/xr.md):
# - 2 s `AgentGate` rate limit on automated scene commands.
# - Local `B` / `Esc` calm hold always overrides remote commands.
# - NO remote microphone-open command exists on this wire; only the person
#   opens the mic locally. `SceneState.micOpen` is strictly read-only.

interface XrHost {
  # Next free ordinal: 2. Version mismatch fails before any capability use.

  # One-shot read-only round-trip check (carried over from rehearsal fixture).
  probe @0 (wireVersion :UInt32, headset :Headset) -> (wireVersion :UInt32);

  # Live typed headset attachment for delivering scene commands and reading
  # `SceneState`. Returns an `XrSession` handle scoped to this SSH channel.
  attachHeadset @1 (wireVersion :UInt32, headset :Headset, instance :Text)
      -> (session :XrSession, wireVersion :UInt32);
}

interface XrSession {
  # Next free ordinal: 2.

  ping @0 () -> (serverTimeNs :UInt64);

  # Report a local user interaction (e.g. choice card selection or calm toggle)
  # back to the kernel with connection-stamped provenance.
  reportChoiceSelected @1 (cueId :Text, optionIndex :UInt32, optionLabel :Text) -> ();
}

interface Headset {
  # Next free ordinal: 2.

  # Check the host version before disclosing a snapshot.
  inspect @0 (wireVersion :UInt32) -> (scene :SceneState);

  # Deliver one typed scene command from the kernel/agent to the headset.
  # Headset enforces local 2 s `AgentGate` and `B`/`Esc` calm hold and reports
  # the exact outcome rather than silently dropping.
  applyCommand @1 (wireVersion :UInt32, cueId :Text, command :XrCommand)
      -> (outcome :XrCommandOutcome);
}

enum StepDir {
  prev @0;
  next @1;
}

enum RecenterMode {
  yaw @0;
  gaze @1;
}

enum ReactTone {
  good @0;
  neutral @1;
  bad @2;
}

struct RecParams {
  seconds @0 :UInt32;
  hasSeconds @1 :Bool;
}

struct WhisperCue {
  target @0 :Text;        # Non-empty buddy/character label.
  text @1 :Text;          # Concise thought-bubble cue.
}

struct ChoicesCue {
  target @0 :Text;        # Non-empty buddy/character label.
  prompt @1 :Text;
  options @2 :List(Text); # At least one non-empty option.
}

# Typed replacement for `xr-cmd/1`. Deliberately excludes any `mic` / remote
# microphone-open arm so remote agents cannot open the headset microphone.
struct XrCommand {
  union {
    calm @0 :Void;
    resume @1 :Void;
    toggleCalm @2 :Void;
    rec @3 :RecParams;
    dist @4 :UInt8;             # 1..=9 scale, not meters.
    bpm @5 :UInt16;             # 30..=300 beats per minute.
    bar @6 :StepDir;
    part @7 :StepDir;
    recenter @8 :RecenterMode;
    react @9 :ReactTone;
    whisper @10 :WhisperCue;
    choices @11 :ChoicesCue;
    sendDraft @12 :Void;
    discardDraft @13 :Void;
    quit @14 :Void;
  }
}

enum XrCommandOutcomeKind {
  applied @0;
  # Local `B` / `Esc` calm hold kept the scene unchanged.
  heldLocal @1;
  # Headset's local 2 s `AgentGate` coalesced/deferred the cue.
  gatedLocal @2;
  # Invalid payload (e.g. distance outside 1..=9, empty target/text/options).
  rejected @3;
  # Channel lost or headset could not confirm before deadline; never auto-retry.
  outcomeUnknown @4;
}

struct XrCommandOutcome {
  kind @0 :XrCommandOutcomeKind;
  detail @1 :Text;        # Empty when unset.
  scene @2 :SceneState;   # Optional post-command snapshot; null if unavailable.
}

struct SceneState {
  calm @0 :Bool;          # True while the local calm hold is active.
  distanceStep @1 :UInt8; # Panel distance on the headset's 1..9 scale, not metres.
  bpm @2 :UInt16;         # Current room tempo (30..=300; 0 = unknown).
  activeBar @3 :UInt32;   # Current engraved bar index (0 = unknown).
  activePart @4 :Text;    # Active score voice/part label (empty = unknown).
  micOpen @5 :Bool;       # Read-only status; only local hardware/UI toggles this.
  recording @6 :Bool;     # True while an on-demand clip capture is active.
  localHoldActive @7 :Bool; # True when local `B`/`Esc` override holds the scene.
}
