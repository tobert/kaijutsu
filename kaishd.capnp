@0x9d5c68ebaf2bdff7;

# Kaijutsu Kaishd Provider RPC Schema
# Standalone Cap'n Proto interface carried exclusively on the `kaijutsu-kaishd`
# SSH subsystem. Never folded into `kaijutsu.capnp` or `kaijutsu-rpc`.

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
}

struct EnvVar {
  name @0 :Text;
  value @1 :Text;
}

struct Hello {
  protocolVersion @0 :UInt32;     # Must be 2
  provider @1 :Text;              # Enrolled SSH key fingerprint (checked against SSH auth)
  workspace @2 :Text;             # Workspace label [A-Za-z0-9_-]{1,128}
  workspaceRoot @3 :Text;         # Canonical display root for pwd / context info consistency
  generation @4 :Text;            # Operator-managed generation [A-Za-z0-9_-]{1,128}
  bootId @5 :Data;                # 16-byte random UUIDv4 minted once at daemon startup
  connSeq @6 :UInt64;             # Monotonic per dial (starts at 1)
  profile @7 :Profile;            # Provider execution profile
  maxConcurrentOps @8 :UInt32;    # Fixed concurrency ceiling (>= 1)
  confinementBackend @9 :Text;    # e.g. "cgroup_v2", "process_priority", "none"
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
  background @11 :Bool;           # Reserved for Wave 3 durable background ops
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
}

# Server handle returned to the daemon on accepted registration.
interface KaishdSession {
  ping @0 () -> ();
}
