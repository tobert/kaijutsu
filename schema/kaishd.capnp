@0x9d5c68ebaf2bdff7;

# Kaijutsu Kaishd Provider RPC Schema
# Standalone Cap'n Proto interface carried exclusively on the `kaijutsu-kaishd`
# SSH subsystem.

enum Profile {
  readOnly @0;
  exec @1;
}

enum Termination {
  normal @0;
  timedOut @1;
  canceled @2;
}

enum RejectReason {
  busy @0;
  policyDenied @1;
  workspaceMismatch @2;
  invalidCwd @3;
  invalidProgram @4;
  staleAnchor @5;
}

struct EnvVar {
  name @0 :Text;
  value @1 :Text;
}

struct Hello {
  protocolMajor @0 :UInt32;       # Another major is refused (schema/README.md)
  provider @1 :Text;              # Enrolled SSH key fingerprint (checked against SSH auth)
  workspace @2 :Text;             # Workspace label [A-Za-z0-9_-]{1,128}
  workspaceRoot @3 :Text;         # Canonical display root for pwd / context info consistency
  generation @4 :Text;            # Operator-managed generation [A-Za-z0-9_-]{1,128}
  bootId @5 :Data;                # 16-byte random UUIDv4 minted once at daemon startup
  connSeq @6 :UInt64;             # Monotonic per dial (starts at 1)
  profile @7 :Profile;            # Provider execution profile
  maxConcurrentOps @8 :UInt32;    # Fixed concurrency ceiling (>= 1)
  confinementBackend @9 :Text;    # e.g. "cgroup_v2", "process_priority", "none"
  label @10 :Text;                # Optional operator-friendly provider label (e.g. "build/linux")
}

struct RunKaishRequest {
  opId @0 :Text;                  # Kernel-minted operation ID (UUIDv7 or 32-hex)
  workspace @1 :Text;
  generation @2 :Text;
  cwd @3 :Text;                   # Workspace-relative path ("" = workspace root)
  program @4 :Text;               # Whole kaish program
  stdin :union {
    none @5 :Void;
    bytes @6 :Data;
  }
  env @7 :List(EnvVar);           # Per-context environment variables
  timeoutMs @8 :UInt64;           # Execution deadline in ms (0 = daemon default)
  outputLimitBytes @9 :UInt32;    # Max combined stdout/stderr bytes
  readOnly @10 :Bool;             # Caller-requested read-only mode
  background @11 :Bool;           # True for durable background ops (must not mutate foreground cwd)
}

struct Reject {
  reason @0 :RejectReason;
  message @1 :Text;
}

struct RunOutcome {
  exitCode @0 :Int32;             # Real exit code (original_code on output spill)
  termination @1 :Termination;
  stdout @2 :Data;
  stderr @3 :Data;
  dataJson @4 :Text;              # JSON-encoded OutputData (empty if none or truncated)
  contentType @5 :Text;           # Optional MIME/content hint
  cwd @6 :Text;                   # Updated workspace-relative cwd
  truncated @7 :Bool;
  durationUs @8 :UInt64;
  sourceHead @9 :Text;            # Optional Git HEAD OID when available
}

struct RunKaishReply {
  union {
    completed @0 :RunOutcome;
    rejected @1 :Reject;
  }
}

struct OpStatus {
  opId @0 :Text;
  state :union {
    running @1 :Void;
    completed @2 :RunOutcome;
    rejected @3 :Reject;
    unknown @4 :Void;
  }
}

# ── Typed host-local file operations ────────────────────────────────

struct FileReadRequest {
  workspace @0 :Text;
  generation @1 :Text;
  cwd @2 :Text;                   # Workspace-relative base cwd
  path @3 :Text;                  # Relative to cwd or workspace-absolute path
  offset @4 :UInt32;              # 1-indexed start line (0 = 1)
  limit @5 :UInt32;               # Max lines (0 = default 2000)
}

struct FileReadOutcome {
  content @0 :Text;               # Annotated with `N:hash→ line` anchors
  totalLines @1 :UInt32;
  shownFrom @2 :UInt32;
  shownTo @3 :UInt32;
  truncated @4 :Bool;
  path @5 :Text;                  # Normalized workspace-relative path
}

struct FileReadReply {
  union {
    ok @0 :FileReadOutcome;
    rejected @1 :Reject;
  }
}

struct OldStringEdit {
  oldString @0 :Text;
  replaceAll @1 :Bool;
}

struct AnchorEdit {
  anchor @0 :Text;                # `N:hash` or `N:hash..M:hash`
}

struct FileEditRequest {
  workspace @0 :Text;
  generation @1 :Text;
  cwd @2 :Text;
  path @3 :Text;
  mode :union {
    oldString @4 :OldStringEdit;
    anchor @5 :AnchorEdit;
  }
  newString @6 :Text;
}

struct FileEditOutcome {
  message @0 :Text;
  path @1 :Text;
  linesChanged @2 :UInt32;
}

struct FileEditReply {
  union {
    ok @0 :FileEditOutcome;
    rejected @1 :Reject;
  }
}

struct FileWriteRequest {
  workspace @0 :Text;
  generation @1 :Text;
  cwd @2 :Text;
  path @3 :Text;
  content @4 :Data;
}

struct FileWriteOutcome {
  bytesWritten @0 :UInt64;
  path @1 :Text;
}

struct FileWriteReply {
  union {
    ok @0 :FileWriteOutcome;
    rejected @1 :Reject;
  }
}

# ── Shareable-fixture CAS artifact staging ─────────────────────────
# Chunked read strictly beneath the provider workspace via Linux openat2
# (BENEATH | NO_SYMLINKS | NO_XDEV). docs/artifacts.md covers who may read a
# private revision.

struct ReadArtifactRequest {
  workspace @0 :Text;
  generation @1 :Text;
  cwd @2 :Text;                   # Workspace-relative base cwd
  path @3 :Text;                  # Relative to cwd or workspace-absolute path
  offset @4 :UInt64;              # Byte offset to start reading from
  maxBytes @5 :UInt32;            # Max bytes for this chunk (0 = default cap)
}

struct ReadArtifactOutcome {
  data @0 :Data;
  totalBytes @1 :UInt64;
  eof @2 :Bool;
  path @3 :Text;                  # Normalized workspace-relative path
}

struct ReadArtifactReply {
  union {
    ok @0 :ReadArtifactOutcome;
    rejected @1 :Reject;
  }
}

# Typed commit inputs. `run.program` is provenance, never a launch command here.
struct CommitRequest {
  run @0 :RunKaishRequest;
  dirs @1 :List(Text);
  messages @2 :List(Text);
}

struct CommitFingerprint {
  version @0 :UInt16;            # 1 = supported; 0 = absent
  digest @1 :Data;               # Exactly 32 bytes
}

# Complete evidence only. If inspection cannot produce it, return `rejected`.
struct CommitEvidence {
  fingerprint @0 :CommitFingerprint;
  added @1 :Text;                # Added text, at most 2 MiB
  message @2 :Text;
  remotes @3 :Text;
  authorEmail @4 :Text;
  committerEmail @5 :Text;
}

struct InspectCommitReply {
  union {
    inspected @0 :CommitEvidence;
    rejected @1 :Reject;
  }
}

# Server bootstrap interface on `kaijutsu-kaishd`.
# Latched to at most one `register` call per SSH channel.
interface KaishdHost {
  register @0 (hello :Hello, provider :KaishdProvider) -> (session :KaishdSession);
}

# Daemon capability exported to the kernel during registration.
interface KaishdProvider {
  ping @0 () -> ();
  runKaish @1 (req :RunKaishRequest) -> (res :RunKaishReply);
  queryStatus @2 (opIds :List(Text)) -> (statuses :List(OpStatus));
  cancel @3 (opId :Text) -> (cancelled :Bool);
  awaitOp @4 (opId :Text) -> (status :OpStatus);
  fileRead @5 (req :FileReadRequest) -> (res :FileReadReply);
  fileEdit @6 (req :FileEditRequest) -> (res :FileEditReply);
  fileWrite @7 (req :FileWriteRequest) -> (res :FileWriteReply);
  readArtifact @8 (req :ReadArtifactRequest) -> (res :ReadArtifactReply);
  inspectCommit @9 (req :CommitRequest) -> (res :InspectCommitReply);
  runGuardedCommit @10 (req :CommitRequest, expectedFingerprint :CommitFingerprint) -> (res :RunKaishReply);
  # Next free ordinal: 11
}

# Server handle returned to the daemon on accepted registration.
interface KaishdSession {
  ping @0 () -> ();
}
