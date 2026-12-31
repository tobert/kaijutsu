@0xc7e4b2a918f03d51;

# Kaijutsu Surface RPC Schema
# Standalone Cap'n Proto interface carried exclusively on the `kaijutsu-surface`
# SSH subsystem. Handshake admits enrolled `KeyRole::Device` and `KeyRole::User`
# keys only.
#
# Generic control & telemetry channel for interactive surfaces (music-stand
# tablets, wall displays, control pads). Complements `audio.capnp` (which owns
# studio audio/MIDI rigs) and `ui.capnp` (which carries transcripts, scores,
# and passive `RenderCue` feeds).
#
# Local surface safety rules enforced on the device:
# - Remote commands apply ONLY while the surface is in Stand Mode (`standMusic`
#   or `standWatch`). Leaving Stand Mode is the immediate local off-switch and
#   causes commands to return `notInStandMode`.
# - A locally pinned chart is never silently yanked by `selectChart` unless
#   `force` is set; pinned charts return `heldLocal` with the live state.
# - Remote `record` requires BOTH Stand Mode AND the local `remoteMicArmed`
#   opt-in toggle on the device; otherwise it returns `micNotArmed`.

interface SurfaceHost {
  # Next free ordinal: 1. Refuses a different protocol major before binding.

  # Attach a live surface capability for state reporting and remote commands.
  attachSurface @0 (protocolMajor :UInt32, surface :SurfaceClient, hello :SurfaceHello)
      -> (session :SurfaceSession);
}

interface SurfaceSession {
  # Next free ordinal: 3.

  ping @0 () -> (serverTimeNs :UInt64);

  # Push an updated state snapshot (mode, chart, part, page, battery, reading
  # mode, mic arming) so `kj surface list` stays fresh without polling devices.
  updateState @1 (state :SurfaceState) -> ();

  # Replace the surface's locally reported temporary aliases (e.g. "trombone 1",
  # "Keegan", "stand 4"). Operators/agents can also edit aliases via `kj surface alias`.
  setAliases @2 (aliases :List(Text)) -> ();
}

interface SurfaceClient {
  # Next free ordinal: 2.

  inspect @0 () -> (state :SurfaceState);

  # Deliver one typed command from the kernel/agent to the surface.
  applyCommand @1 (cueId :Text, command :SurfaceCommand)
      -> (outcome :SurfaceCommandOutcome);
}

enum SurfaceKind {
  stand @0;
  tablet @1;
  display @2;
  other @3;
}

enum SurfaceMode {
  chat @0;
  standMusic @1;
  standWatch @2;
  contexts @3;
  ledger @4;
  background @5;
}

enum SurfaceReadingMode {
  off @0;
  color @1;
  blackWhite @2;
}

enum SurfaceBrightnessMode {
  auto @0;
  dim @1;
  medium @2;
  bright @3;
  max @4;
}

enum RecordStopAction {
  save @0;
  send @1;
  discard @2;
}

struct SurfaceHello {
  instance @0 :Text;             # Stable device/instance ID (e.g. hardware serial).
  kind @1 :SurfaceKind;
  label @2 :Text;                # Human-readable device label (e.g. model name).
  initialAliases @3 :List(Text); # Optional local aliases at attach time.
  initialState @4 :SurfaceState;
}

struct SurfaceState {
  mode @0 :SurfaceMode;
  contextId @1 :Text;            # Active context UUID (empty if none).
  contextLabel @2 :Text;
  activeChartKey @3 :Text;
  activeChartTitle @4 :Text;
  activePart @5 :Text;           # Active voice/part ID (empty = Full Score).
  currentPage @6 :UInt32;        # 1-based page number (0 = unknown/none).
  totalPages @7 :UInt32;
  pinned @8 :Bool;
  staffScalePct @9 :UInt16;
  readingMode @10 :SurfaceReadingMode;
  brightnessMode @11 :SurfaceBrightnessMode;
  audioMonitorEnabled @12 :Bool;
  remoteMicArmed @13 :Bool;      # Read-only; only local UI toggles this.
  recording @14 :Bool;
  batteryPct @15 :Int8 = -1;     # -1 = unknown, 0..=100.
  charging @16 :Bool;
  displayHz @17 :UInt16;
}

struct SelectChartCmd {
  chartKey @0 :Text;             # Empty or "latest" follows latest chart.
  force @1 :Bool;                # Override local pin when true.
}

struct PageTarget {
  union {
    next @0 :Void;
    prev @1 :Void;
    page @2 :UInt32;             # 1-based page index.
  }
}

struct SurfaceCue {
  text @0 :Text;
  durationSecs @1 :UInt16;       # 0 = device default (e.g. 8 s).
}

struct DisplayCmd {
  hasReadingMode @0 :Bool;
  readingMode @1 :SurfaceReadingMode;
  hasBrightness @2 :Bool;
  brightness @3 :SurfaceBrightnessMode;
  hasStaffScale @4 :Bool;
  staffScalePct @5 :UInt16;      # 75..=150.
}

struct RecordCmd {
  union {
    start :group {
      maxSecs @0 :UInt16;        # 0 = device default (e.g. 60 s).
    }
    stop :group {
      action @1 :RecordStopAction;
    }
  }
}

struct SurfaceCommand {
  union {
    openContext @0 :Text;        # Context UUID or label.
    selectChart @1 :SelectChartCmd;
    selectPart @2 :Text;         # Empty = Full Score, else voice ID (e.g. "V:2" or "2").
    turnPage @3 :PageTarget;
    setPinned @4 :Bool;
    showCue @5 :SurfaceCue;
    setDisplay @6 :DisplayCmd;
    setAudioMonitor @7 :Bool;
    record @8 :RecordCmd;
  }
}

enum SurfaceCommandOutcomeKind {
  applied @0;
  # Surface is not in Stand Mode (Chat, Contexts, Ledger, or backgrounded).
  notInStandMode @1;
  # Local Pinned chart prevented silent chart replacement.
  heldLocal @2;
  # Remote record refused because local "Allow remote mic" toggle is off.
  micNotArmed @3;
  # Local rate limit coalesced/deferred the command.
  gatedLocal @4;
  # Invalid payload or unsupported target on this device.
  rejected @5;
  # Channel lost or surface did not confirm before deadline.
  outcomeUnknown @6;
}

struct SurfaceCommandOutcome {
  kind @0 :SurfaceCommandOutcomeKind;
  detail @1 :Text;               # Optional message or CAS hash for saved clip.
  state @2 :SurfaceState;        # Optional post-command snapshot.
}
