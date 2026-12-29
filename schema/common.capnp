@0xcf8aefce4544e500;

# Kaijutsu Shared Wire Value Types
# Pure value leaf schema: structs and enums only, ZERO `interface` definitions.
# Imported by `ui.capnp`, `console.capnp`, `control.capnp`, `audio.capnp`, and
# `video.capnp` so `capnpc` emits one canonical Rust type module in
# `kaijutsu-wire` instead of incompatible per-subsystem duplicates.

# W3C Trace Context for distributed tracing across SSH boundaries.
struct TraceContext {
  traceparent @0 :Text;
  tracestate @1 :Text;
}

struct Identity {
  username @0 :Text;
  displayName @1 :Text;
  principalId @2 :Data;   # 16-byte PrincipalId (UUIDv7)
}

# Globally unique block identifier (binary 16-byte UUIDv7 values).
struct BlockId {
  contextId @0 :Data;     # 16-byte ContextId (UUIDv7)
  principalId @1 :Data;   # 16-byte PrincipalId (UUIDv7)
  seq @2 :UInt64;
}

# Why a call was refused because of the caller's standing (gate verdict or
# capability decision), carried as a typed result rather than a transport error.
enum RefusalKind {
  denied @0;
  pending @1;
  gateUnavailable @2;
  capabilityDenied @3;
  facadeDenied @4;
  loadoutDenied @5;
}

# Approval-ledger ask status, shared by `Refusal.ask` and `control.capnp`.
enum AskStatus {
  pending @0;
  claimed @1;
  allowed @2;
  denied @3;
  expired @4;
  abandoned @5;
}

struct AskRef {
  requestId @0 :Text;
  status @1 :AskStatus;
}

struct Refusal {
  kind @0 :RefusalKind;
  reason @1 :Text;
  subject @2 :Text;
  ask @3 :AskRef;
  remedy @4 :Text;
}

# Information about an attached peer on the roster.
struct PeerInfo {
  nick @0 :Text;
  attachedAt @1 :UInt64;  # Unix timestamp ms
}

# Live state of one track, answered from the beat scheduler's in-memory truth.
struct TrackInfo {
  id @0 :Text;
  scoreContextId @1 :Data;
  playing @2 :Bool;
  playheadTick @3 :Int64;
  periodUs @4 :UInt64;
  beatsPerPhrase @5 :UInt64;
  beatCount @6 :UInt64;
  lastEpochNs @7 :UInt64;
  clockKind @8 :Text;
  attached @9 :List(Data);
}

# Why a VFS operation refused, carried as a RESULT rather than thrown. POSIX
# semantics with a stable wire encoding across platforms.
enum VfsErrorKind {
  ok @0;                 # no error; the only value that means success
  notFound @1;           # ENOENT — also "no mount point for this path"
  permissionDenied @2;   # EACCES — includes a path that escapes its mount root
  readOnly @3;           # EROFS — a property of the mount, not of the caller
  notADirectory @4;      # ENOTDIR
  isADirectory @5;       # EISDIR
  notEmpty @6;           # ENOTEMPTY
  alreadyExists @7;      # EEXIST
  invalidPath @8;        # EINVAL — also "not a symbolic link"
  crossDevice @9;        # EXDEV
  tooManySymlinks @10;   # ELOOP
  nameTooLong @11;       # ENAMETOOLONG
  # A `/r` client share's session is gone — somebody's laptop went away.
  # Distinct from `io`: the mount itself vanished.
  disconnected @12;      # ENOTCONN
  timedOut @13;          # ETIMEDOUT — the session may live; this op did not answer
  io @14;                # EIO, and anything with no better name
}

# Shared audio/MIDI timing directives carried on `AudioEvents` (`audio.capnp`)
# and read-only passive UI `BlockEvents` (`ui.capnp`).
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

# Result of one `executeKj` (`Console` and `UiKernel`).
struct ExecuteKjOutcome {
  union {
    ok :group {
      exitCode @0 :Int32;
      stdout @1 :Text;
      stderr @2 :Text;
      commandBlockId @3 :BlockId;
      latchCommand @4 :Text;
      latchTarget @5 :Text;
      latchMessage @6 :Text;
      hasLatch @7 :Bool;
      # `KjResult`'s structured data, JSON-encoded — empty when the verb
      # produced none. Always wired when available: there is no `--json`
      # flag and no opt-in parameter, so the RPC does not grow the `kj`
      # surface while keeping the typing intact across the wire, and a
      # client can `jq` it the same way kaish can.
      #
      # The value is also persisted onto the OUTPUT block
      # (`block_output_data` → `set_output`), reachable only by following
      # the change feed and correlating — and `commandBlockId`, not the
      # output block's id, is what this method returns. This field is the
      # return path for a value the call already produced.
      #
      # Some `kj` verbs do not populate `.data` yet.
      data @8 :Text;
      # True iff `commandBlockId` names a real block. False for a quiet
      # run, which authors no blocks — `commandBlockId` carries no meaning
      # in that case.
      hasCommandBlockId @10 :Bool;
    }
    refused @9 :Refusal;
  }
}
