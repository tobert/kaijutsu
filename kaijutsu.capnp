@0xb8e3f4a9c2d1e0f7;

# Kaijutsu RPC Schema
# Cap'n Proto interface for kernel-based collaborative spaces

# ============================================================================
# Core identity and primitives
# ============================================================================
# Distributed tracing, who is talking, and the block address every other type is keyed by.

# W3C Trace Context for distributed tracing across SSH boundary.
# See: https://www.w3.org/TR/trace-context/
struct TraceContext {
  traceparent @0 :Text;   # e.g. "00-4bf92f3577b6a8141fea3e3b0aa7d3f5-00f067aa0ba902b7-01"
  tracestate @1 :Text;    # vendor-specific key=value pairs (optional, may be empty)
}

struct Identity {
  username @0 :Text;
  displayName @1 :Text;
  principalId @2 :Data;   # 16-byte PrincipalId (UUIDv7)
}

# Block identifier — globally unique across all contexts and agents.
# Uses typed UUIDs (binary, 16 bytes each) instead of strings.
struct BlockId {
  contextId @0 :Data;   # 16-byte ContextId (UUIDv7)
  principalId @1 :Data;     # 16-byte PrincipalId (UUIDv7)
  seq @2 :UInt64;
}

# ============================================================================
# Block vocabulary
# ============================================================================
# What a block is, how it is queried, and how it is filtered — the shared nouns everything below spells with.

# Role in conversation (User/Model terminology for collaborative peer model)
enum Role {
  user @0;
  model @1;
  system @2;
  tool @3;
  asset @4;
}

# Execution/processing status
enum Status {
  pending @0;
  running @1;
  done @2;
  error @3;
  # An unsubmitted compose draft. A draft is a real block owned by one
  # principal; submitting it flips this status and keeps the block and its
  # text. Never hydrated, never counted as live work.
  draft @4;
  # Started, then stopped, and cannot advance without a decision from someone
  # else — distinct from `pending`, which never started. The gate is the one
  # producer: a call that recorded a durable ask and ran nothing settles here
  # rather than `error`, because an unanswered question is not a refusal.
  # Live work but not active work; never a source of turn liveness.
  waiting @5;
}

# Block content type: what a block *is*.
# Mechanism metadata lives in companion enums:
# - ToolKind on ToolCall/ToolResult: which execution engine (Shell, Mcp, Builtin)
# - DriftKind on Drift: how content transferred (Push, Pull, Merge, Distill)
# - ErrorPayload on Error: structured diagnostics
# - NotificationPayload on Notification: broker-emitted tool/log events
# - ResourcePayload on Resource: MCP resource contents
enum BlockKind {
  text @0;
  thinking @1;
  toolCall @2;
  toolResult @3;
  drift @4;
  file @5;
  error @6;
  notification @7;
  resource @8;
  # Operator/UI telemetry — rc stdout, hook output, kernel diagnostics.
  # Hydrator skips unconditionally so the LLM never sees them.
  trace @9;
  # Groomable task/plan item (household-agent grooming). Lifecycle rides
  # `taskStatus` (a Text field below, same convention as `contentType` —
  # no dedicated capnp enum). Subtasks reuse `parentId`.
  task @10;
}

# Which execution engine handled a tool call/result.
enum ToolKind {
  shell @0;     # kaish shell execution (shell_execute RPC)
  mcp @1;       # MCP tool invocation (via registered MCP server)
  builtin @2;   # Kernel builtin tool (no external process)
  hosted @3;    # Provider-run tool inside the model's reply (never run by the kernel)
}

# How a drift block arrived from another context.
enum DriftKind {
  push @0;          # User manually pushed content
  pull @1;          # User pulled/requested content
  merge @2;         # Context merge (fork coming home)
  distill @3;       # LLM-summarized before transfer
  notification @4;  # External notification (MCP resource updates, system events)
  fork @5;          # Fork marker (ephemeral, summarizes the fork operation)
}

# Submit routing: explicit mode instead of prefix-sniffing.
enum InputMode {
  chat @0;
  shell @1;
}

# The player's edge at submit time: the newest block a client had shown, and
# how much of it if it was still streaming. See BlockSnapshot's edge fields
# and submitInput.
struct InputEdge {
  blockId @0 :BlockId;
  shown @1 :UInt64;
  hasShown @2 :Bool;
}

# One styled range over a block's STRIPPED content.
# Byte-addressed into `content`, always on UTF-8 char boundaries. Colors are
# semantic (palette index or raw truecolor), resolved at draw time — themes
# apply to terminal output.
struct StyleSpan {
  start @0 :UInt32;              # Byte offset of span start in content
  end @1 :UInt32;                # Byte offset of span end (exclusive)
  # fg/bg color kind: 0 = none, 1 = indexed (value = palette slot 0-255),
  # 2 = rgb (value = 0x00RRGGBB).
  fgKind @2 :UInt8;
  fgValue @3 :UInt32;
  bgKind @4 :UInt8;
  bgValue @5 :UInt32;
  # Attribute bitset, mirrors Rust StyleAttrs: 1=bold 2=dim 4=italic
  # 8=underline 16=inverse 32=strikethrough 64=blink.
  attrs @6 :UInt16;
}

# Flat block snapshot — all fields present, some unused depending on kind.
struct BlockSnapshot {
  # Identity. Author (who PLAYED) is derived from id.principalId — there is no
  # separate author field. The hyoushigi `track` below is the LANE (where the
  # clip lives), never the author; one track's blocks span multiple principals
  # (player + beat()).
  id @0 :BlockId;

  # DAG structure
  parentId @1 :BlockId;
  hasParentId @2 :Bool;          # True if parentId is set

  # Classification
  role @3 :Role;
  status @4 :Status;
  kind @5 :BlockKind;
  createdAt @6 :UInt64;          # Unix timestamp in milliseconds

  # Content (all blocks)
  content @7 :Text;              # Main text content
  contentType @8 :Text;         # MIME hint (e.g. "text/markdown"); empty = heuristic detection
  collapsed @9 :Bool;           # For thinking blocks

  # Hydration control
  # ephemeral: displayed but excluded from LLM hydration (system-managed —
  #   human-only output like help text/status that would waste model context).
  # excluded: user-curated exclusion, toggled during staging.
  ephemeral @10 :Bool;
  excluded @11 :Bool;

  # Tool call (toolCall)
  toolName @12 :Text;            # Tool name for toolCall
  toolInput @13 :Text;           # JSON-encoded input for toolCall
  toolUseId @14 :Text;           # LLM-assigned invocation ID ("toolu_01ABC…") — on ToolCall + ToolResult
  toolKind @15 :ToolKind;        # Which execution engine (shell/mcp/builtin)
  hasToolKind @16 :Bool;         # True if toolKind is set (enum default 0=shell is valid)

  # Tool result (toolResult)
  toolCallId @17 :BlockId;       # Reference to parent toolCall block
  exitCode @18 :Int32;           # Exit code for toolResult
  hasExitCode @19 :Bool;         # True if exitCode is set (Int32 value type)
  isError @20 :Bool;             # True if toolResult is an error
  stderr @21 :Text;              # Standard error stream — persisted separately from content (stdout)
  hasStderr @22 :Bool;           # True if stderr is set (distinguishes "" from unset)

  # Structured output data for richer formatting. An absent pointer means
  # no structured output; a present empty value is still structured output.
  outputData @23 :OutputData;

  # File metadata (file blocks)
  filePath @24 :Text;            # Path for file-kind blocks (e.g. "/src/main.rs")

  # Drift (cross-context transfer)
  sourceContext @25 :Data;       # 16-byte ContextId of originating context
  sourceModel @26 :Text;         # Model that produced this content
  driftKind @27 :DriftKind;      # How this block arrived (push/pull/merge/distill)
  hasDriftKind @28 :Bool;        # True if driftKind is set (enum default 0=push is valid)

  # Error payload (error blocks)
  errorPayload @29 :ErrorPayload;
  hasErrorPayload @30 :Bool;

  # Notification payload (notification blocks)
  notificationPayload @31 :NotificationPayload;
  hasNotificationPayload @32 :Bool;

  # Resource payload (resource blocks)
  resourcePayload @33 :ResourcePayload;
  hasResourcePayload @34 :Bool;

  # Hyoushigi timeline — set only on blocks materialized from a committed
  # timeline cell; absent on every ordinary block. `tick` is the timeline
  # coordinate; `track` is the stable lane identity (DAW sense), never the
  # author (author stays id.principalId).
  tick @35 :Int64;
  hasTick @36 :Bool;             # True if tick is set (Int64 value type)
  track @37 :Text;
  hasTrack @38 :Bool;            # True if track is set (None ⇔ hasTrack=false)

  # Reasoning-continuity token for Thinking blocks — opaque, provider-agnostic
  # "rehydratable" marker: verbatim Anthropic/Gemini signature, or a provider
  # nonce. Absent on non-reasoning blocks.
  signature @39 :Text;
  hasSignature @40 :Bool;        # True if signature is set (distinguishes "" from unset)

  # Task lifecycle status (task blocks). "" falls back to "open" — same
  # "empty = default" convention as contentType (no dedicated capnp enum).
  taskStatus @41 :Text;

  # Styled spans + ingest provenance. Empty list =
  # no spans; empty provenanceTransform = no provenance tag (the "empty =
  # unset" convention, like contentType/taskStatus). The byte-exact original
  # never rides the wire — `kj block original` reads it from the kernel.
  styleSpans @42 :List(StyleSpan);
  provenanceTransform @43 :Text;
  provenanceVersion @44 :UInt32;

  # Kernel-derived one-line summary of a completed Thinking block's text.
  # "" falls back to "none" — same "empty = unset" convention as
  # contentType/taskStatus. Display only: never fed back into hydration.
  summary @45 :Text;

  # The player's edge at submit time: the newest block a client had shown, and
  # how much of it if it was still streaming. Set on a user block promoted from
  # a draft that carried an edge; absent otherwise.
  edgeBlockId @46 :BlockId;
  hasEdgeBlockId @47 :Bool;
  edgeShown @48 :UInt64;
  hasEdgeShown @49 :Bool;

  # Optional input origin/modality on a user block (e.g. "android-speech" when
  # dictated on Android). "" falls back to none (normal typed input) — same
  # "empty = unset" convention as contentType/taskStatus/summary.
  inputSource @50 :Text;
}

# Scalar block metadata carried by onBlockMetadataChanged.
#
# These fields are set (typically once) after a block is inserted — e.g. the
# real exit code and stderr written when a shell command finishes. They are
# separate from the block's text, and a client applies them as they arrive.
struct BlockMetadata {
  exitCode @0 :Int32;
  hasExitCode @1 :Bool;       # True if exitCode is set
  isError @2 :Bool;
  contentType @3 :Text;       # MIME type; empty falls back to heuristic
  ephemeral @4 :Bool;
  toolUseId @5 :Text;         # LLM-assigned tool invocation id ("" if unset)
  stderr @6 :Text;            # Standard error stream
  hasStderr @7 :Bool;         # True if stderr is set (distinguishes "" from unset)
  # Task lifecycle status (BlockKind::Task only); "" falls back to "open",
  # same "empty = default" convention as contentType.
  taskStatus @8 :Text;
  # Kernel-derived summary (Thinking blocks only); "" falls back to "none",
  # same "empty = unset" convention as contentType/taskStatus.
  summary @9 :Text;
}

# Query for fetching blocks — union of all/byIds/byFilter
struct BlockQuery {
  union {
    all @0 :Void;
    byIds @1 :List(BlockId);
    byFilter @2 :BlockFilter;
  }
}

# Filter criteria for block queries
struct BlockFilter {
  kinds @0 :List(BlockKind);
  hasKinds @1 :Bool;
  roles @2 :List(Role);
  hasRoles @3 :Bool;
  statuses @4 :List(Status);
  hasStatuses @5 :Bool;
  limit @6 :UInt32;
  maxDepth @7 :UInt32;
  parentId @8 :BlockId;
  hasParentId @9 :Bool;
}

# Server-side filter for block event subscriptions.
# Empty lists = unconstrained. All constraints are AND'd.
struct BlockEventFilter {
  contextIds @0 :List(Data);         # 16-byte ContextId UUIDs
  hasContextIds @1 :Bool;            # Needed because empty list ≠ unconstrained
  eventTypes @2 :List(BlockFlowKind);
  hasEventTypes @3 :Bool;
  blockKinds @4 :List(BlockKind);
  hasBlockKinds @5 :Bool;
}

# Discriminant for BlockFlow event variants (for subscription filtering).
enum BlockFlowKind {
  inserted @0;
  deleted @1;
  statusChanged @2;
  collapsedChanged @3;
  moved @4;
  outputChanged @5;
  metadataChanged @6;
  contextSwitched @7;
  excludedChanged @8;
  # A render directive, not a block-level event — never meaningfully
  # filterable by context/kind (see `BlockFlow::matches_filter`'s unconditional
  # bypass for `RenderCue`). Kept 1:1 with the Rust `BlockFlowKind` enum anyway
  # so the two never drift silently out of sync.
  renderCue @9;
  # A low-rate beat reference for the sink's continuous timebase (the metronome
  # phasor). Also a directive — bypasses `matches_filter` like `renderCue`.
  beatSync @10;
  # Retired in wire version 7; streaming text uses Kernel.readText @66.
  retired11 @11;
  textReplaced @12;
  # style_spans/provenance changed after insert — reprojection
  # (`kj block reproject`) or a late-arriving ingest projection.
  spansChanged @13;
}

# ============================================================================
# Errors and notifications
# ============================================================================
# Structured payloads for Error, Notification, and Resource blocks (BlockSnapshot's kind-specific fields).

# What system produced the error.
enum ErrorCategory {
  tool @0;
  stream @1;
  rpc @2;
  render @3;
  parse @4;
  validation @5;
  kernel @6;
  context @7;
}

# Why a VFS operation refused, carried as a RESULT rather than thrown. POSIX semantics with a stable wire encoding: a
# raw errno cannot cross this wire, because the numbers differ by platform
# (ENOTEMPTY is 39 on Linux and 66 on macOS) and a macOS client talks to a
# Linux kernel. Each side maps this to its own platform's numbers.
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

# Why a call was refused because of the CALLER'S STANDING — a gate verdict
# or a capability decision, carried as a RESULT rather than thrown. The transport cannot express this: capnp's error
# kinds are failed/overloaded/disconnected/unimplemented, and none of them
# means "denied".
#
# The boundary is narrow on purpose. A refusal belongs here only when it is
# about who asked. A rejected label is about the name, a read-only mount is
# a property of the mount, and a peer's verdict belongs to the peer; those
# use `(success, error)`, `VfsErrorKind`, and their own types.
enum RefusalKind {
  # A human or a rule decided no. The same call gets the same answer.
  denied @0;
  # A durable ask is recorded and NOTHING RAN. The action runs when the
  # answer lands, not when this call returned. Do other work and come back;
  # retrying in a loop mints duplicate asks.
  pending @1;
  # An ask hook fired and never reached a verdict — nothing was wired to
  # run the gate, or the ledger could not be reached. Fails closed like a
  # denial, but it is a broken control rather than an answer.
  gateUnavailable @2;
  # The named tool is not in this context's capability allow-set.
  capabilityDenied @3;
  # The named facade is not in this context's capability allow-set.
  facadeDenied @4;
  # The tool exists in the broker's registry; this context's loadout does
  # not grant it. Distinct from a name that resolves to nothing at all.
  loadoutDenied @5;
}

# Where an ask stands. Mirrors the ledger's own status; the correspondence
# is pinned by a kernel test.
enum AskStatus {
  pending @0;
  claimed @1;
  allowed @2;
  denied @3;
  expired @4;
  abandoned @5;
}

# The durable ask a refusal belongs to. Present whenever the gate got far
# enough to commit a row; absent on a capability refusal, which asks nobody,
# and on the two gate faults that happen before anything durable exists.
#
# `requestId` is the handle a caller polls with and later presents to
# redeem. It is never rendered into prose and parsed back out.
struct AskRef {
  requestId @0 :Text;
  status @1 :AskStatus;
}

# A refusal delivered as a result.
struct Refusal {
  kind @0 :RefusalKind;
  # Why, in one line. Branch on `kind`; do not match on this text.
  reason @1 :Text;
  # What refused, or what is missing: a hook id for a gate, a tool or facade
  # name for a capability. Empty when there is nothing to name.
  subject @2 :Text;
  # Absent when no durable ask exists.
  ask @3 :AskRef;
  # The command that changes the answer — answering the ask, or granting the
  # capability. Empty when nothing the caller can run would help.
  remedy @4 :Text;
}

# ── Typed ledger (docs/approval-identity.md) ─────────────────────────────
# Clients read and answer the approval ledger with these, with no context:
# the ledger is kernel-wide, and an answer is recorded in the ledger, not
# in a transcript. `kj ledger list|show` renders the same values.
# An absent Text pointer means the field has no value.

enum AskOrigin {
  # A PreCall hook asks before execution.
  hook @0;
  # A result hook reviews captured output; approval never executes source.
  hookResult @1;
  # The shell gate asked before executing a command.
  shellGate @2;
  # A privileged `kj` verb gated itself.
  kjVerb @3;
  # A drift into the ROOT console waits for its human; never runs source.
  drift @4;
  # A refused context waits for its reviewer; an allow sends its work again.
  refusal @5;
  # A held post on a curated board waits for the board's reviewer; never runs source.
  board @6;
}

# A principal and the name its character sheet gives it now.
struct PrincipalRef {
  id @0 :Data;
  name @1 :Text;
}

# What a client needs to show an ask as a card or an indicator.
struct AskSummary {
  requestId @0 :Text;
  status @1 :AskStatus;
  origin @2 :AskOrigin;
  # Empty when the stored id is malformed.
  contextId @3 :Data;
  description @4 :Text;
  # Each statement the ask covers, rendered.
  statements @5 :List(Text);
  # Absent pointers: the row does not record that identity.
  requester @6 :PrincipalRef;
  performer @7 :PrincipalRef;
  reviewer @8 :PrincipalRef;
  createdAtMs @9 :Int64;
  decidedAtMs @10 :Int64;
  hasDecidedAt @11 :Bool;
  # The model's ToolCall block whose invocation raised the ask. Absent when
  # no tool call did.
  toolCallBlockId @12 :BlockId;
  # The root character of the ask's lineage. Absent when the lineage has no
  # live root, so only the assigned reviewer may reassign the ask.
  lineageRoot @13 :PrincipalRef;
  # Whether the ask carries the shell program an approval would run.
  hasExecSource @14 :Bool;
}

# One free variable's value at ask time.
struct AskEnv {
  name @0 :Text;
  # Absent when the variable was unset.
  value @1 :Text;
}

struct AskDecision {
  # Absent when a rule decided it.
  decidedBy @0 :PrincipalRef;
  # `allow_once`, `deny`, `prompt_cancelled`, `auto_allow`, and so on.
  option @1 :Text;
  rememberScope @2 :Text;
  autoReason @3 :Text;
}

struct AskDetail {
  summary @0 :AskSummary;
  instance @1 :Text;
  tool @2 :Text;
  hookId @3 :Text;
  label @4 :Text;
  execSource @5 :Text;
  cwd @6 :Text;
  env @7 :List(AskEnv);
  # Absent while open, and on an ask that ended without an answer.
  decision @8 :AskDecision;
  redeemedAtMs @9 :Int64;
  hasRedeemedAt @10 :Bool;
  publicationAbandoned @11 :Text;
  # Each time the ask changed reviewer, oldest first.
  reassignments @12 :List(AskReassignment);
}

# One change of an ask's reviewer. `by` equal to `to` is a takeover.
struct AskReassignment {
  # Absent on an ask that had no reviewer recorded.
  from @0 :PrincipalRef;
  to @1 :PrincipalRef;
  by @2 :PrincipalRef;
  atMs @3 :Int64;
}

enum AskView {
  # Pending asks, oldest first.
  queue @0;
  # Decided asks, newest first.
  history @1;
}

# A decided `status` selects the history view by itself.
struct AskFilter {
  view @0 :AskView;
  status @1 :AskStatus;
  hasStatus @2 :Bool;
  origin @3 :AskOrigin;
  hasOrigin @4 :Bool;
  # Only asks created at or after this unix-epoch millisecond.
  sinceMs @5 :Int64;
  hasSince @6 :Bool;
  limit @7 :UInt32;
  # False lists every matching ask.
  hasLimit @8 :Bool;
}

enum AskVerdict {
  allow @0;
  deny @1;
  # The reviewer's prompt was cancelled rather than answered.
  promptCancelled @2;
}

enum RememberScope {
  # The context and principal that asked.
  session @0;
  # Any context or principal presenting the same statement and label.
  always @1;
  # The character that performed the ask, in any context it performs in.
  # An allow covers a context-targeting kj verb only when that character
  # directs the target.
  character @2;
}

# A standing rule an answer asks for.
struct Remember {
  scope @0 :RememberScope;
  # Remember the command family rather than the exact text.
  family @1 :Bool;
}

# Whether a requested standing rule was written. The answer stands either way.
struct RememberResult {
  learned @0 :Bool;
  note @1 :Text;
}

enum AskAnswerFailureKind {
  notFound @0;
  # The caller is not the assigned reviewer, or performed the work.
  notReviewer @1;
  # Another answer, an expiry, or a cancellation got there first.
  alreadyAnswered @2;
  # The ask's context is archived and runs nothing.
  archived @3;
  # The request was invalid or the ledger refused it for another reason.
  refused @4;
}

struct AskAnswered {
  # The ask after the change.
  summary @0 :AskSummary;
  # Absent when no standing rule was requested.
  remembered @1 :RememberResult;
}

struct AskAnswerFailure {
  kind @0 :AskAnswerFailureKind;
  message @1 :Text;
}

struct AskAnswerOutcome {
  union {
    answered @0 :AskAnswered;
    failed @1 :AskAnswerFailure;
  }
}

# ── Refusable results ────────────────────────────────────────────────────
# The methods a gate or a capability can refuse. Each returns one of
# these instead of a bare value, so a refusal cannot be missed by a caller
# that forgot to check a flag: the union makes the match exhaustive.

struct ShellExecuteOutcome {
  union {
    ok @0 :BlockId;         # commandBlockId
    refused @1 :Refusal;
  }
  operationId @2 :Text;     # durable handle, including when waiting for approval
  commandBlockId @3 :BlockId;
}

struct EditInputOutcome {
  union {
    ok @0 :UInt64;          # ackVersion
    refused @1 :Refusal;
  }
}

struct SubmitInputOutcome {
  union {
    ok @0 :BlockId;         # commandBlockId
    refused @1 :Refusal;
  }
}

struct CommitCaptureOutcome {
  union {
    ok @0 :BlockId;
    refused @1 :Refusal;
  }
}

# One stdio MCP server a client declares for a context
# (`declareContextMcpServers`). `command` is an executable path, or a bare
# name the kernel finds on its own PATH; it runs on the kernel host.
struct ContextMcpServer {
  name @0 :Text;
  command @1 :Text;
  args @2 :List(Text);
  env @3 :List(EnvVar);

  struct EnvVar {
    name @0 :Text;
    value @1 :Text;
  }
}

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

# How severe the error is.
enum ErrorSeverity {
  warning @0;
  error @1;
  fatal @2;
}

# Structured error payload for Error blocks.
struct ErrorPayload {
  category @0 :ErrorCategory;
  severity @1 :ErrorSeverity;
  code @2 :Text;              # Stable machine-readable ID (empty = None)
  detail @3 :Text;            # Full diagnostic text (empty = None)
  hasSpan @4 :Bool;
  spanLine @5 :UInt32;
  spanColumn @6 :UInt32;
  spanLength @7 :UInt32;
  hasSourceKind @8 :Bool;
  sourceKind @9 :BlockKind;
}

# What a notification is about.
enum NotificationKind {
  toolAdded @0;
  toolRemoved @1;
  log @2;
  promptsChanged @3;
  coalesced @4;
  toolChanged @5;
  toolLoaded @6;
}

# Severity for Log notifications. Kept in sync with kaijutsu-types::LogLevel.
enum LogLevel {
  trace @0;
  debug @1;
  info @2;
  warn @3;
  error @4;
}

# Structured notification payload for Notification blocks.
struct NotificationPayload {
  instance @0 :Text;            # MCP instance id (never empty)
  kind @1 :NotificationKind;
  hasLevel @2 :Bool;            # True iff `level` applies (Log events)
  level @3 :LogLevel;
  tools @4 :List(Text);         # ToolAdded/Removed — names in the batch (1+); empty otherwise
  hasCount @5 :Bool;            # True iff `count` applies (Coalesced)
  count @6 :UInt32;
  detail @7 :Text;              # Expandable body — empty = None
}

# Structured resource payload for Resource blocks.
# Exactly one of `text`/`blobBase64` is populated per read, signaled by the
# corresponding `has*` flag. Binary bodies stay base64-encoded end-to-end.
struct ResourcePayload {
  instance @0 :Text;                  # MCP instance id (never empty)
  uri @1 :Text;
  mimeType @2 :Text;                  # empty unless hasMimeType
  hasMimeType @3 :Bool;
  size @4 :UInt64;                    # 0 unless hasSize
  hasSize @5 :Bool;
  text @6 :Text;                      # empty unless hasText
  hasText @7 :Bool;
  blobBase64 @8 :Text;                # empty unless hasBlob
  hasBlob @9 :Bool;
  hasParentResourceBlockId @10 :Bool;
  parentResourceBlockId @11 :BlockId;
}

# ============================================================================
# The context change feed
# ============================================================================
#
# One ordered feed per context. A client applies domain facts here; it never
# decodes a storage engine's encoding of them, and therefore never links a
# text engine.

# Text added at the END of a block's text. The kernel decided this was an
# append while it held the mutation lock — coordinates only, never the name of
# the tool or function that made the edit — so the client's whole job is to
# append `suffix` to what it already holds.
struct TextAppend {
  blockId @0 :BlockId;
  suffix @1 :Text;
}

# A block's text changed in a way that was not an append. Carries the whole
# after-text: an insert in the middle, a delete, and a splice are all this.
# NEVER compare character counts to decide whether anything changed: a replace
# can keep the count.
struct TextReplace {
  blockId @0 :BlockId;
  content @1 :Text;
}

# A block was authored, with the position it landed at.
#
# The position is not redundant with the snapshot: the wire `BlockSnapshot`
# carries no ordering key, so a client that received only the snapshot would
# know the block exists and not where it goes. `hasAfterId` false means "at
# the beginning".
struct BlockInsert {
  block @0 :BlockSnapshot;
  afterId @1 :BlockId;
  hasAfterId @2 :Bool;
}

# A block's styled spans (and/or provenance tag) changed after insert —
# reprojection or a late-arriving ingest projection. Snapshot-only fields:
# never on BlockHeader, never in metadataChanged (that struct is scalar-only
# by charter).
struct BlockSpansChange {
  blockId @0 :BlockId;
  styleSpans @1 :List(StyleSpan);
  provenanceTransform @2 :Text;   # "" = no provenance tag
  provenanceVersion @3 :UInt32;
}

# A block moved. `hasAfterId` false means "to the beginning".
struct BlockMove {
  blockId @0 :BlockId;
  afterId @1 :BlockId;
  hasAfterId @2 :Bool;
}

struct BlockStatusChange {
  blockId @0 :BlockId;
  status @1 :Status;
}

# One boolean flag flipped. Which flag is carried by the `ContextEvent` union
# arm (`collapsedChanged` / `excludedChanged`), not by a field here, so an
# unhandled arm is a compile error rather than a silently ignored flag name.
struct BlockFlagChange {
  blockId @0 :BlockId;
  value @1 :Bool;
}

struct BlockMetadataChange {
  blockId @0 :BlockId;
  metadata @1 :BlockMetadata;
}

struct BlockOutputChange {
  blockId @0 :BlockId;
  # An absent pointer clears structured output. Preserve present empty values.
  output @1 :OutputData;
}

# One accepted change to a context. Deliberately a union of domain facts:
# blocks authored, edited, completed, excluded — Kaijutsu's vocabulary, not a
# text engine's.
struct ContextEvent {
  # The context version this ONE change brought the context to.
  #
  # Not redundant with the delivery's version, which is only the last one in
  # the batch. A client filters per event, because a batch can straddle
  # anything: a snapshot served in the middle of a burst means some events in
  # a delivery are already in the snapshot and some are not, and a per-delivery
  # comparison has to choose all-or-nothing. Choosing "all" duplicates text
  # (a batch of v5,v6,v7 against a snapshot at v6 replays v5 and v6); choosing
  # "none" loses v7. Per-event versions make the question answerable.
  version @0 :UInt64;

  union {
    blockInserted @1 :BlockInsert;
    blockDeleted @2 :BlockId;
    blockMoved @3 :BlockMove;
    # textAppended @4 retired in wire version 7; streaming text uses Kernel.readText @66.
    retired4 @4 :Void;
    textReplaced @5 :TextReplace;
    statusChanged @6 :BlockStatusChange;
    collapsedChanged @7 :BlockFlagChange;
    excludedChanged @8 :BlockFlagChange;
    metadataChanged @9 :BlockMetadataChange;
    outputChanged @10 :BlockOutputChange;
    spansChanged @11 :BlockSpansChange;
  }
}

# One block cursor in a `Kernel.readText` poll.
struct TextReadRequest {
  blockId @0 :BlockId;
  # Opaque generation token returned by the previous readText for this block.
  # Pass 0 on first read (or after a replacement) to read from offset 0.
  gen @1 :UInt64;
  # Unicode scalar (`char`) offset the caller already holds for `gen`.
  # Ignored when `gen` differs from the server's current generation.
  have @2 :UInt64;
}

# One block's text delta or full replacement returned by `Kernel.readText`.
struct TextReadSlice {
  blockId @0 :BlockId;
  # Current opaque generation token for this block's text buffer.
  gen @1 :UInt64;
  # True when `text` appends at `offset` within `gen`; false when `gen`
  # changed or `have > len` and `text` is a full replacement from offset 0.
  isAppend @2 :Bool;
  # Starting Unicode scalar (`char`) offset of `text` in `gen`.
  offset @3 :UInt64;
  # Total Unicode scalar (`char`) length of the block's current text.
  len @4 :UInt64;
  # UTF-8 text from `offset` to `len` (empty when `have == len` on same `gen`).
  text @5 :Text;
  # True when the block is no longer streaming (Done, Error, or missing).
  finished @6 :Bool;
  # True when the block was deleted or does not exist in this context.
  missing @7 :Bool;
  # Recent stream rate in Unicode scalar chars per second (0 when idle/finished).
  rate @8 :Float32;
  # Milliseconds since the last delta arrived on this block (0 when none recorded).
  lastDeltaAgeMs @9 :UInt64;
}

# The client's end of the feed.
interface ContextObserver {
  # Next free ordinal: 2. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # One delivery carries an ordered batch of changes and the version they
  # bring the client to: applying `events` in order makes the client's state
  # exactly the context at `version`.
  #
  # Batching is native here — a burst of streamed tokens is one call, and a
  # tool's final output text and its `Done` status arrive together instead of
  # racing.
  #
  # Order is the contract. Events are in kernel-accepted order across ALL
  # blocks in the delivery; an event for one block is never moved ahead of an
  # earlier event for another. A delivery is a window, never a reordering.
  #
  # Timing artifacts (render cues, beat sync) do NOT ride this feed. Batching
  # trades latency for fewer messages, which the musical timebase cannot take.
  onContextChanged @0 (contextId :Data, events :List(ContextEvent),
                       version :UInt64);

  # This feed is over and was not resumable — the subscriber could not keep up,
  # or the server is going away. `deliveredVersion` is the last version this
  # observer was actually brought to. Do not patch forward from it: re-subscribe
  # and fetch a fresh snapshot with `getBlocks` (which returns its own version).
  onTerminated @1 (reason :SubscriptionEndReason, deliveredVersion :UInt64);
}

# Why a push subscription ended. Additive: an unknown enumerant decodes as the
# default, which is the honest "we don't know" answer.
enum SubscriptionEndReason {
  # The subscriber's bounded queue filled — it could not keep up.
  slowSubscriber @0;
  # The server is going away (shutdown, kernel restart).
  serverShutdown @1;
  # Replaced by a newer subscription from the same client instance.
  superseded @2;
  # The server cannot produce a correct stream and is ending it rather than
  # sending one it knows is wrong. Nothing is wrong with
  # the client; recovery is the same refetch as any other ending.
  internalFault @3;
}

# ============================================================================
# Block events
# ============================================================================
# The BlockEvents push channel, kernel-wide with a server-side filter.

# Callback for receiving block updates from server
#
# # Delivery contract
#
# Every method carries `subSeq`: a per-SUBSCRIPTION monotonic counter starting
# at 1, incremented once per callback the server issues on this subscription.
# The kernel's FlowBus is lossless per subscriber — a subscriber that cannot
# keep up is terminated, not silently truncated — so a gap in `subSeq` can
# only mean one of:
#
#   * you were terminated for falling behind (`onSubscriptionTerminated`
#     arrives, and the connection is dropped right after), or
#   * you resubscribed / reconnected and the counter restarted at 1.
#
# It can NEVER mean "the server quietly lost an event". A client that sees a
# gap without a termination has found a kernel bug and should say so loudly.
#
# Methods on the musical-time lane (`onRenderCue`, `onBeatSync`) count on their
# OWN sequence, because a missed beat is missed on purpose and must not look
# like a hole in the block stream.
interface BlockEvents {
  # Next free ordinal: 13. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  onBlockInserted @0 (contextId :Data, block :BlockSnapshot, afterId :BlockId, hasAfterId :Bool, subSeq :UInt64);
  onBlockDeleted @1 (contextId :Data, blockId :BlockId, subSeq :UInt64);
  onBlockCollapsed @2 (contextId :Data, blockId :BlockId, collapsed :Bool, subSeq :UInt64);
  onBlockMoved @3 (contextId :Data, blockId :BlockId, afterId :BlockId, hasAfterId :Bool, subSeq :UInt64);
  onBlockStatusChanged @4 (contextId :Data, blockId :BlockId, status :Status, subSeq :UInt64);

  # Session control events (server → client)
  onContextSwitched @5 (contextId :Data, subSeq :UInt64);

  # Block excluded flag changed (staging curation)
  onBlockExcludedChanged @6 (contextId :Data, blockId :BlockId, excluded :Bool, subSeq :UInt64);

  # Scalar metadata changed (exit code, stderr, content type, …).
  onBlockMetadataChanged @7 (contextId :Data, blockId :BlockId, metadata :BlockMetadata, subSeq :UInt64);

  # Structured output changed independently of block text. An absent output
  # pointer clears it; a present empty value remains structured output.
  onBlockOutputChanged @8 (contextId :Data, blockId :BlockId, output :OutputData, subSeq :UInt64);

  # Render a cue. A kernel directive (`kj play`, a track render), not a block
  # change, carried on this channel because it already fans out to every
  # attached client. `contextId` is the originating context.
  #
  # Musical-time lane: `subSeq` counts separately from the block stream and a
  # gap is legitimate: a stalled sink misses cues rather than replaying stale
  # ones.
  onRenderCue @9 (contextId :Data, cue :RenderCue, subSeq :UInt64);

  # A beat reference for the sink's continuous timebase. Emitted at a low rate
  # while a track's clock rolls; the sink's phasor extrapolates the beats
  # between and slews toward each reference. Like onRenderCue, a directive that
  # fans out to every attached client, on the musical-time lane. `contextId` is
  # the track's score context (the same key onRenderCue uses), so a sink can
  # associate a beat with its track.
  onBeatSync @10 (contextId :Data, beatRef :BeatRef, subSeq :UInt64);

  # A bounded MIDI request/reply at one sink. The one round-trip member of this
  # otherwise fire-and-forget set: the kernel asks a specific sink a question
  # and awaits its answer over the connection that sink already holds.
  #
  # Unlike every method above, this is NOT a fan-out: the kernel picks the ONE
  # connection whose sink reported the device present (the presence store's
  # SinkAttribution) and calls it there. Sending a device dialogue to every
  # attached client would mean several ears answering for gear only one of
  # them has.
  #
  # - `portOrDevice` — a device profile name (`keystep-pro`, resolved through
  #   the sink's own routing table, exactly as a device-addressed control cue
  #   is) or a backend port address (`"24:0"`) when the caller already knows
  #   the port. The kernel sends the device name; it never learns ALSA
  #   numbers.
  # - `payload` — complete MIDI bytes to send (a whole F0…F7 SysEx).
  # - `replyMatch` — leading bytes the reply must start with (`F0 7E` for a
  #   universal Identity Reply); traffic that doesn't match is ignored, so a
  #   chatty device can't answer the wrong question.
  # - `timeoutMs` — the sink's own bound on the wait. The kernel enforces a
  #   slightly larger overall deadline so a wedged sink can't hang the caller.
  #
  # Errors are LOUD: unplugged, unroutable, no reply before the timeout, or a
  # sink with no exchange client all come back as a failed call, never as an
  # empty reply and never as a hang.
  exchange @11 (portOrDevice :Text, payload :Data, replyMatch :Data, timeoutMs :UInt32)
      -> (reply :Data);

  # The lag kick. This subscription is over: the client could not drain its
  # per-subscriber queue fast enough, so the kernel terminated it rather than
  # let it keep a view of the log with holes in it. Sent best-effort with a
  # short deadline, immediately before the server tears the RPC connection
  # down, so a client that never implements this method still recovers by the
  # ordinary reconnect path, without knowing why.
  #
  # The contract for the client: this is NOT a resumable gap. Reconnect,
  # re-subscribe, and re-fetch a snapshot (`Kernel.getBlocks` for the block
  # feed); do not try to patch forward from the last `subSeq`, because the
  # events between are gone by construction.
  #
  # - `reason` — why the subscription ended.
  # - `topic` — the FlowBus topic whose event could not be enqueued.
  # - `delivered` — how many events this subscription successfully received;
  #   equals the last `subSeq` the client should have seen.
  # - `capacity` — the queue depth that was exceeded, for the operator.
  onSubscriptionTerminated @12 (reason :SubscriptionEndReason, topic :Text,
                                delivered :UInt64, capacity :UInt64);
}

# ============================================================================
# Editor
# ============================================================================
# Renderer-facing state for the in-app vi editor.

# Renderer-facing snapshot of an in-app editor session (the vi/edit builtin).
# Carries everything a renderer draws.
struct EditorState {
  session @0 :UInt64;
  text @1 :Text;
  cursor @2 :UInt64;     # char offset of the cursor
  mode @3 :Text;         # vim mode label; "" = none/normal
  dirty @4 :Bool;        # buffer differs from the last open/save checkpoint
  commandLine @5 :Text;  # the ":"-line while command mode is active (":wq"); "" = bar unfocused
  message @6 :Text;      # transient status/error line (vim E492); "" = none
  selection @7 :EditorSelection;  # visual-mode selection; unset outside visual mode
  path @8 :Text;         # the current file of the session's argument list
  argIndex @9 :UInt32;   # 0-based position of the current file in the argument list
  argCount @10 :UInt32;  # number of files in the argument list
}

# Text a key batch yanked into the unnamed register. `editorKeys` returns it
# to the client that sent the keys, so that client can write its system
# clipboard; it is not part of `EditorState` and never rides a push.
struct EditorYank {
  text @0 :Text;
  linewise @1 :Bool;     # whole lines: `text` ends in a newline
}

# The vim visual-mode kind a selection came from.
enum SelectionShape {
  charwise @0;   # v
  linewise @1;   # V
  blockwise @2;  # <C-v>
}

# A visual-mode selection as the char ranges a renderer highlights. Each span
# is half-open over char offsets into `EditorState.text`, in document order.
# Charwise and linewise selections have one span; a blockwise selection has
# one span per line that reaches its left column. A span covering a "\n"
# selects the line break, drawn as one cell past the line's last char.
struct EditorSelection {
  shape @0 :SelectionShape;
  spans @1 :List(CharSpan);
}

# A half-open range of char offsets: [start, end).
struct CharSpan {
  start @0 :UInt64;
  end @1 :UInt64;
}

# How a register's text puts: charwise inside a line, linewise on its own
# lines below the cursor, blockwise as a column.
enum RegisterShape {
  charwise @0;
  linewise @1;
  blockwise @2;
}

# One write an editor made to its text registers. A store applies it with
# the same put the editor used, so stores that apply the same writes in the
# same order hold the same text registers.
struct RegisterWrite {
  union {
    yank @0 :Void;     # the unnamed register and "0 take the text
    delete @1 :Void;   # the unnamed register takes it; the delete ring
                       # when it holds a line break, "- otherwise
    named @2 :Text;    # one of a-z, 1-9 or -: that register and the unnamed
                       # one; the delete ring does not shift
  }
  text @3 :Text;
  shape @4 :RegisterShape;
}

# One text register's content.
struct RegisterCell {
  name @0 :Text;   # one character: `"` (unnamed), 0-9, -, or a-z
  text @1 :Text;
  shape @2 :RegisterShape;
}

# Callback for receiving editor-session state pushes (the in-app vi editor).
# The push channel exists so a peer's write to an open block reaches every
# renderer the instant it lands — collaborative editing, not poll lag.
interface EditorEvents {
  # Next free ordinal: 4. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  onEditorState @0 (state :EditorState);
  onEditorClosed @1 (sessionId :UInt64);
  # A write the kernel accepted into this connection's principal's
  # registers, from another connection or a kernel vi session. `seq` orders
  # the principal's writes. The client applies it between keys and does not
  # send it back.
  onRegisterWrite @2 (seq :UInt64, write :RegisterWrite);
  # A session the connection's principal opened (`vi <path>`, `kj vi open`,
  # `fg`): the renderer takes the screen. The kernel sends it only to editor
  # subscriptions whose connection principal opened the session — never to
  # another principal's windows. A client that lacks this method answers with
  # an unimplemented error, which the kernel reads as "cannot pop editors".
  onEditorOpen @3 (state :EditorState);
}

# ============================================================================
# Turn lifecycle push channel
# ============================================================================
# Turn completion is the one fact about a turn that every client needs and no
# client can compute. Before this channel, clients inferred it by polling block
# status — a heuristic that cannot tell "finished" from "cancelled" from "still
# thinking", and that gets slower and less certain as a turn gets longer.
#
# The kernel pushes start and outcome in publication order. A client
# attaching mid-turn can miss the start and recover from listContexts.

# Why a turn stopped. 1:1 with kernel `TurnStopReason` and with the ACP v1
# `stopReason` vocabulary — end_turn / cancelled / max_tokens /
# max_turn_requests. The soft/hard cancel split matches `interruptContext`'s
# `immediate` flag: a soft cancel lets the in-flight model call finish (whole
# phrase), a hard one aborts mid-token (fragment).
enum TurnStopReason {
  endTurn @0;             # model finished; ACP end_turn
  cancelledSoft @1;       # interruptContext(immediate = false); ACP cancelled
  cancelledImmediate @2;  # interruptContext(immediate = true);  ACP cancelled
  maxTokens @3;           # provider hit the output ceiling; ACP max_tokens
  maxIterations @4;       # agentic tool-iteration cap; ACP max_turn_requests
}

# Who asked for the turn. Interactive turns announce like every other turn;
# consumers that must ignore them (the kernel's own OODA Act) filter here.
enum TurnOrigin {
  interactive @0;   # a player submitted a prompt (prompt / submitInput)
  autonomous @1;    # the kernel drove itself (kj fork --prompt, drift, cruise)
}

# Callback for receiving turn-outcome pushes. Kernel-wide, exactly like
# `subscribeEditor` — the event names its context rather than the subscription
# filtering to one, so a client watching several contexts needs one channel.
interface TurnEvents {
  # Every callback carries the same 16-byte TurnId assigned at admission.
  # Context identity alone cannot distinguish overlapping turns. principalId
  # names the requester; outputBlockId names the performing author.
  # Next free ordinal: 3. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # A turn reached an ending the driver arrived at on purpose. `outputBlockId`
  # is the model's last text block; `hasOutputBlock` is false (and the id
  # meaningless) when the turn produced no text at all.
  onTurnCompleted @0 (contextId :Data, principalId :Data,
                      outputBlockId :BlockId, hasOutputBlock :Bool,
                      stopReason :TurnStopReason, origin :TurnOrigin, turnId :Data);
  # A turn BROKE — hydration failure, provider/stream error. Not a cancel:
  # a cancelled turn arrives as onTurnCompleted with a cancelled stopReason.
  onTurnFailed @1 (contextId :Data, principalId :Data, error :Text,
                   origin :TurnOrigin, turnId :Data);
  # An interactive or autonomous turn was admitted. A submission that
  # joins a running turn shares its identity and emits no second start.
  # Startup can fail before this event. Reconcile outcomes by turnId.
  onTurnStarted @2 (contextId :Data, principalId :Data, turnId :Data);
}

# ============================================================================
# Contexts
# ============================================================================
# A context's identity and metadata, plus staged cross-context drift.

# What the provider calls made about a context outside its turns have cost, for one role.
# The three figures read as `costMicros`, `costPricedCalls` and `costUnpricedCalls` do.
struct RoleCost {
  role @0 :Text;                  # "guardian", "judge", "replay" or "probe"
  micros @1 :UInt64;
  pricedCalls @2 :UInt64;
  unpricedCalls @3 :UInt64;
}

# Information about a registered context (used by listContexts)
struct ContextHandleInfo {
  id @0 :Data;                    # 16-byte ContextId (UUIDv7) — the real identity
  label @1 :Text;                 # Optional human-friendly name (mutable)
  parentId @2 :Data;              # 16-byte ContextId of parent (empty = no parent)
  provider @3 :Text;             # Backend name of the context's `model` slot; empty = the context has none
  model @4 :Text;                # Model id of the context's `model` slot; empty = the context has none
  createdAt @5 :UInt64;
  traceId @6 :Data;               # 16-byte OTel trace ID for context-scoped tracing
  forkKind @7 :Text;              # "full"/"filtered"/"compact" or empty
  archivedAt @8 :UInt64;          # 0 = active, else Unix millis when archived
  keywords @9 :List(Text);        # Synthesis keywords (empty if not yet synthesized)
  topBlockPreview @10 :Text;      # Preview of most representative block (empty if none)
  contextState @11 :Text;         # "live"/"staging"/"concluded"/"archived" (default "live")
  concludedAt @12 :UInt64;        # 0 = not concluded, else Unix millis of the explicit `conclude` act
  liveStatus @13 :Status;         # live activity: running (working) / error (last turn failed) / else idle
  lastActivityAt @14 :UInt64;     # Unix millis of the most recent block append/mutation; 0 = never/unknown
  trackId @15 :Text;              # Track this context is attached to (empty = unattached; TrackIds are never empty)
  promotedAt @16 :UInt64;         # 0 = not promoted, else Unix millis of the promotion (preserved when moving a pin)
  demotedAt @17 :UInt64;          # 0 = not demoted, else Unix millis of the explicit push to the demoted ring
  pausedAt @18 :UInt64;           # 0 = not paused, else Unix millis of the explicit pause; gating deferred (`kj context pause`)

  # Context-window usage — the bottom-dock gauge's wire spine. Resolved
  # kernel-side from the SAME KernelDb::get_context_usage + the binding
  # slot's context window + shared percentage helper that
  # `kj context info --json` uses, so the two surfaces can never disagree.
  # `contextUsedTokens` is the LAST completed call's fill (input+output),
  # NOT a running total across turns — see `ContextUsageRow`.
  contextWindow @19 :UInt64;         # 0 = unknown (the binding slot holds no window, or no usage yet)
  contextUsedTokens @20 :UInt64;         # 0 = no usage yet (this context has never completed an LLM call)
  contextUsedPct @21 :Float32 = -1.0; # -1.0 = unknown (window unconfigured or no usage yet). This struct's
                                         # usual "0 = unknown" convention doesn't work here because 0.0 is a
                                         # legitimate value (a fresh context is genuinely 0% used), so -1.0 is
                                         # the dedicated sentinel — never clamped, never fabricated. The schema
                                         # default is -1.0 (not capnp's usual 0), so a builder that never calls
                                         # setContextUsedPct decodes as "unknown", never a false Some(0.0).

  # Background-process state, from the host-process registry, scoped to the
  # processes THIS context started. An aggregate for an ambient display; the
  # background-process tools return the per-process detail.
  backgroundRunningCount @22 :UInt32;           # 0 = none running right now
  backgroundOldestRunningStartedAt @23 :UInt64; # Unix ms of the OLDEST still-running process; 0 = nothing running
  backgroundLastFinishedAt @24 :UInt64;         # Unix ms the most-recently-finished process ended; 0 = none finished yet
                                                 # (including one that finished >DEFAULT_RETENTION ago and was reaped —
                                                 # the registry's own forgetting is this field's natural TTL)
  backgroundLastFinishedStatus @25 :Text;       # "exited"/"killed" for the process backgroundLastFinishedAt describes;
                                                 # empty = none finished yet
  backgroundLastExitCode @26 :Int32 = -1;       # exit code for an "exited" finish; -1 sentinel = "killed" or none
                                                 # (real exit codes, incl. 128+signal, are never negative)

  # Advisory hostname the registering client self-reported (`kj session
  # attach --host`), set once at creation and never overwritten by a later
  # attach from another machine. Empty = unknown: a creation path with no
  # client to ask. The server trusts the self-report: this is observability,
  # not authentication. `kj context info`/`list` render empty as "-".
  originHost @27 :Text;

  # Durable working directory, the same fact `getContextCwd`/`setContextCwd`
  # read and write, carried here so a listing caller never has to loop a
  # per-context RPC. Empty = none recorded.
  cwd @28 :Text;

  # Cache health: the rest of the context's last-call usage record, beside
  # `contextWindow`/`contextUsedTokens` above. 0 = unknown or none on every
  # field below, never a guessed value.
  lastCallAt @29 :UInt64;       # Unix MILLISECONDS `context_usage.updated_at` of the last completed call; 0 = never
  cacheReadTokens @30 :UInt64;  # `context_usage.cache_read_tokens` of the last completed call
  cacheWriteTokens @31 :UInt64; # `context_usage.cache_write_tokens` of the last completed call
  cacheTtlSecs @32 :UInt64;     # TTL the last call's cache breakpoints actually chose, in seconds
                                 # (300 ephemeral, 3600 extended, longest wins when mixed); 0 = the
                                 # provider/request declared no cache TTL (DeepSeek, a local model,
                                 # or a request with no breakpoints)
  inputTokens @33 :UInt64;      # `context_usage.input_tokens`: the last call's whole prompt, cache reads and
                                 # writes included for every provider; `contextUsedTokens` is this plus the
                                 # completion. The cache share's denominator. 0 = unknown/none
  # What this context's turns have cost (`kj price`): micro-dollars over the calls a
  # price covered, and how many calls were and were not priced. A call is unpriced when no price was
  # in force when its turn started or the price lacks a rate the call needed. Both counts 0 = the
  # context has no recorded calls; priced 0 with unpriced > 0 = every call's cost is unknown.
  costMicros @34 :UInt64;
  costPricedCalls @35 :UInt64;
  costUnpricedCalls @36 :UInt64;

  # What the context is, read from its performer and the character pointers
  # (docs/character.md, "A person, the console, MCP sessions, the judge").
  # Clients decide from these, never from a label.
  performer @37 :Text;          # The performer's name; empty = the context has no performer
  performedByPerson @38 :Bool;  # The performer is a root character (a person): no model turns, the draft runs as shell
  isRootConsole @39 :Bool;      # Some character's `root_ctx` names this context
  isConsole @40 :Bool;          # Some character's `console_ctx` names this context
  isMcpSession @41 :Bool;       # The parent (`parentId`) is the MCP hub some character's `mcp_hub_ctx` names

  # Live context HUD telemetry and posture (`kaijutsu_types::ContextHud`).
  # 0 / -1.0 / empty = absent or off, matching the sentinels above.
  isCouncilBackend @42 :Bool;
  heldRefusal @43 :Bool;
  controlCount @44 :UInt32;
  decideProgram @45 :Text;
  gateLabel @46 :Text;
  bumpStreak @47 :UInt32;
  bumpLimit @48 :UInt32;
  lastBumpFlavor @49 :Text;
  judgingTool @50 :Text;
  judgingStartedAt @51 :UInt64;
  vibe @52 :Text;
  councilPhase @53 :Text;
  councilTps @54 :Float32 = -1.0;
  councilTtftMs @55 :UInt32;
  councilEntropy @56 :Text;
  modelEffort @57 :Text;  # Effort configured on the context's model slot. Empty when unset.
  turnInFlight @58 :Bool;  # An accepted turn is queued or running.
  sideCosts @59 :List(RoleCost);  # Cost outside the context's turns, by role; not part of `costMicros`. Empty = no such calls.
  pinnedSlot @60 :Int8 = -1;  # Reserved roster digit 0–9; -1 = no pin.
}

# Information about a staged drift (pending content transfer)
struct StagedDriftInfo {
  id @0 :UInt64;
  sourceCtx @1 :Data;             # 16-byte ContextId
  targetCtx @2 :Data;             # 16-byte ContextId
  content @3 :Text;
  sourceModel @4 :Text;
  driftKind @5 :DriftKind;
  createdAt @6 :UInt64;
}

# ============================================================================
# Music and time
# ============================================================================
# Wire types for the render-cue / beat-sync musical timebase and live track state.

# A render directive crossing the seam to an off-box sink. Mirrors
# kaijutsu_audio::RenderCue: mime-keyed symbolic content (or a CAS hash the
# sink resolves), scheduled at receipt + lead. Audio samples, clip records,
# MIDI and ABC all ride this one struct and the sink dispatches on `mime`.
struct RenderCue {
  mime @0 :Text;          # dispatch key: audio/wav, audio/midi, text/vnd.abc, …
  leadNanos @1 :UInt64;   # relative schedule lead; sink fires at receipt+lead. 0 = now.
  union {
    inline @2 :Data;      # inline symbolic content / tiny sample bytes
    casHash @3 :Text;     # hex ContentHash — resolved from CAS at the sink
  }
  # Sender wallclock (ns since UNIX_EPOCH) at emission, as BeatRef.epochNs.
  # 0 = unstamped: a cue with no meaningful emission instant, such as a flush
  # directive. A sink back-dates `leadNanos` by the age of the cue on receipt,
  # so transfer latency cannot walk the render out of phase with the click.
  epochNs @4 :UInt64;
  # The beat coordinate this cue is placed at (1 tick == 1 beat), stamped by
  # the kernel for a track-committed cell. Unset for directive cues with no
  # track or beat (transport flush, `kj play`'s play-now, cache warming), which
  # dispatch immediately whatever the sink's clock mode.
  onsetBeat @5 :Float64;
  hasOnsetBeat @6 :Bool;  # True if onsetBeat is set (distinguishes 0.0 from unset)
}

# A low-rate beat reference for a sink's continuous local timebase. Mirrors
# kaijutsu_audio::BeatRef: the fractional beat coordinate at emission, the
# tempo, and the sender's wallclock at emission (epochNs). The sink back-dates
# each reference to its own emission instant rather than folding every buffered
# reference at one receipt time, which would walk the phasor several beats
# after a delivery flood. epochNs == 0 means unstamped: the sink uses receipt
# time. The phasor never hard-resyncs: a fresh reference nudges it.
struct BeatRef {
  beat @0 :Float64;       # fractional beat coordinate at emission; integers are onsets
  tempoBps @1 :Float64;   # tempo in beats per second (120 BPM == 2.0)
  epochNs @2 :UInt64;     # sender wallclock (ns since UNIX_EPOCH) at emission; 0 = unstamped
}

# One MIDI port as a reporting sink sees it. Backend-neutral by construction: `name` is the port's display
# name — what profile match strings match on — and `address` is the backend's
# own handle for it ("client:port" under ALSA, a unique id under CoreMIDI),
# opaque to the kernel and carried for logs/disambiguation only. No ALSA
# client numbers ever reach a profile.
struct MidiPortFact {
  name @0 :Text;
  address @1 :Text;
}

# Live state of one track (a clock domain: named cadence + score + attached
# contexts). Answered from the beat scheduler's IN-MEMORY
# truth: the persisted `tracks` row's playhead lags (written only on transport
# transitions), so the wire never reads the row. Used by listTracks.
struct TrackInfo {
  id @0 :Text;                    # TrackId — the human name ([a-z0-9_-], never empty)
  scoreContextId @1 :Data;        # 16-byte ContextId of the track's score context
  playing @2 :Bool;               # transport: whether the clock is rolling
  playheadTick @3 :Int64;         # musical time (event-counted; freezes on pause)
  periodUs @4 :UInt64;            # beat period (the tempo knob), microseconds
  beatsPerPhrase @5 :UInt64;
  beatCount @6 :UInt64;           # beats elapsed while playing (resets on kernel restart)
  lastEpochNs @7 :UInt64;         # wall clock (ns) of the most recent beat; 0 = never fired
  clockKind @8 :Text;             # clock driver: "system" or "modeled"
  attached @9 :List(Data);        # 16-byte ContextIds currently bound to this track
}

# ============================================================================
# Skills
# ============================================================================
# Metadata for one Markdown skill in the kernel's `/config/skills` catalog.
# `uri` is the canonical `kj://skills/<slug>/SKILL.md` resource URI.

struct SkillMetadata {
  name @0 :Text;                  # directory slug (`[a-z0-9-]`), unique
  description @1 :Text;           # first-line frontmatter description
  uri @2 :Text;                   # canonical `kj://skills/<slug>/SKILL.md`
}

# ============================================================================
# VFS and mounts
# ============================================================================
# The virtual filesystem's wire types and its RPC interface.

enum FileType {
  file @0;
  directory @1;
  symlink @2;
}

struct FileAttr {
  size @0 :UInt64;
  kind @1 :FileType;
  perm @2 :UInt32;
  mtimeSecs @3 :UInt64;        # Seconds since UNIX epoch
  mtimeNanos @4 :UInt32;       # Nanoseconds
  nlink @5 :UInt32;            # Hard links; 0 when the backend does not track them
  generation @6 :UInt64;       # Content version, the coherence primitive. A client
                                # compares this, not the mtime, to decide whether to
                                # re-read; 0 means unknown. A host-backed file has no
                                # counter, so it is derived from mtime nanoseconds:
                                # equal means unchanged, and a rewound mtime moves it
                                # backwards.
}

# One node of a recursive `Vfs.snapshot` walk. Self-recursive via `children`.
struct SnapshotNode {
  name @0 :Text;
  kind @1 :FileType;
  size @2 :UInt64;
  mtimeSecs @3 :UInt64;        # Seconds since UNIX epoch
  childCount @4 :UInt32;       # Real child count, even when `children` is cut by depth/cap
  ignored @5 :Bool;            # gitignore classification: metadata, never a filter
  generation @6 :UInt64;       # Per-directory listing-generation stamp; 0 for files
  children @7 :List(SnapshotNode);
  truncatedHere @8 :Bool;      # This node's children were cut (depth or entry cap)
  denied @9 :Bool;             # The walk was REFUSED here (permission denied on the
                               # listing/attributes) — distinct from truncatedHere: a cut
                               # is the walker's budget, a denial is the filesystem saying
                               # no, reported on the node without failing the walk
}

interface Vfs {
  # Next free ordinal: 5. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # `error` is `ok` on success. A refused read is a RESULT, not a transport
  # fault: a read-only mount or an unreadable directory is the filesystem
  # answering, and the caller must be able to tell it from a broken
  # connection without reading prose.
  #
  # Zero-length `data` with `error = ok` is EOF, unchanged. A short read is
  # not EOF — the next request resumes at the advanced offset.
  read @0 (path :Text, offset :UInt64, size :UInt32)
      -> (data :Data, error :VfsErrorKind);

  # Writing
  write @1 (path :Text, offset :UInt64, data :Data) -> (written :UInt32);
  create @2 (path :Text, mode :UInt32) -> (attr :FileAttr);

  # Recursive listing walk with generation stamps, VFS-mediated (never touches the host filesystem
  # directly) so nested mounts and virtual backends compose correctly.
  # `depth` (0 = just `root`, no children walked) and `maxEntries` (total
  # node count in the reply tree, root included) are both caller-supplied but
  # server-clamped to a hard ceiling regardless of what's asked — walking `/`
  # with no cap must be structurally impossible. `generation` mirrors
  # `root.generation` (a quick staleness check without descending the tree);
  # `truncated` is true iff ANY node in the reply has `truncatedHere` set (a
  # cheap "is this reply complete" check without walking the whole tree). A
  # backend error mid-walk fails the whole call rather than returning a
  # partial tree that would look indistinguishable from an intentional cut.
  snapshot @3 (path :Text, depth :UInt32, maxEntries :UInt32)
      -> (root :SnapshotNode, generation :UInt64, truncated :Bool);

  # Attributes only, no data: a client compares `attr.generation` against a
  # cached value and skips `read` when it has not moved. A refused lookup is a
  # transport fault here, unlike `read`'s `VfsErrorKind` result.
  getattr @4 (path :Text) -> (attr :FileAttr);
}

# ============================================================================
# LLM
# ============================================================================
# Per-kernel multi-provider LLM request/response and configuration types.

struct LlmRequest {
  content @0 :Text;       # The prompt text
  contextId @1 :Data;     # 16-byte ContextId — target context for response blocks
  inputSource @2 :Text;   # Optional input origin/modality (e.g. "android-speech"); empty = normal typed input
}

# ============================================================================
# Tools
# ============================================================================
# Generic tool-call vocabulary.

struct ToolSchema {
  name @0 :Text;
  description @1 :Text;
  inputSchema @2 :Text;  # JSON Schema for params
  category @3 :Text;
}

# ============================================================================
# Shell and output
# ============================================================================
# kaish structured output types.

enum EntryType {
  text @0;
  file @1;
  directory @2;
  executable @3;
  symlink @4;
}

struct OutputNode {
  name @0 :Text;
  entryType @1 :EntryType;
  text @2 :Text;             # content when hasText=true; None vs Some("") distinction
  hasText @3 :Bool;
  cells @4 :List(Text);
  children @5 :List(OutputNode);
}

struct OutputData {
  headers @0 :List(Text);
  hasHeaders @1 :Bool;       # None vs Some([]) distinction
  root @2 :List(OutputNode);
  richJson @3 :Text;   # kj / builtin structured payload (JSON-encoded); empty = none. See OutputData::rich_json.
}

# ── Kernel-hosted kaish REPL sessions (Ctrl+Z) ──────────────────────────────

enum ReplJobKind {
  client @0;
  kaish @1;
  editor @2;
}

struct ReplJobInfo {
  id @0 :UInt64;
  kind @1 :ReplJobKind;
  status @2 :Text;
  command @3 :Text;
  current @4 :Bool;
}

struct ReplEntry {
  id @0 :UInt64;
  command @1 :Text;
  stdout @2 :Text;
  stderr @3 :Text;
  exitCode @4 :Int32;
  elapsedMs @5 :UInt64;
  dataJson @6 :Text;
}

struct ReplSnapshot {
  replId @0 :UInt64;
  contextId @1 :Data;
  cwd @2 :Text;
  lastExitCode @3 :Int32;
  entries @4 :List(ReplEntry);
  history @5 :List(Text);
  jobs @6 :List(ReplJobInfo);
}

struct ReplExecReply {
  entry @0 :ReplEntry;
  cwd @1 :Text;
  jobs @2 :List(ReplJobInfo);
  resumeClient @3 :Bool;
  hostSuspend @4 :Bool;
}

# ============================================================================
# Peers
# ============================================================================
# Named roster entries for attached clients (the TUI, MCP servers). The
# kernel never calls a peer back: a peer is presence, not an endpoint.

# Configuration for attaching a peer.
struct PeerConfig {
  nick @0 :Text;              # Stable role (e.g. "kaijutsu-tui"); shared across windows of one principal.
  instance @1 :Text;          # Unique-per-process token (a UUID the peer mints once), so two
                              # windows of the same nick coexist. Empty → keyed by nick.
}

# Information about an attached peer.
struct PeerInfo {
  nick @0 :Text;
  attachedAt @1 :UInt64;      # Unix timestamp ms
}

# The one kernel→daemon request channel: an audio node's daemon serves the
# kernel's `kj audio` verbs. Only kernel code holds the capability and the
# kernel sends it a closed action set (inventory, keep, keep_status,
# keep_retry, keep_cancel, keep_release); no client can forward a request.
interface AudioNodeCommands {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # `params` and `result` are JSON bytes.
  request @0 (action :Text, params :Data) -> (result :Data);
}

# ============================================================================
# Approval-ledger change notification
# ============================================================================
# Carries every ask that changed after the subscriber's generation, each in
# its current state, and the generation they bring the subscriber to. The
# kernel stamps each ask with the generation of its latest change in the
# same transaction as the change, so a subscriber that has seen generation
# `g` misses nothing by asking for asks stamped after `g`. Changes inside a
# delivery window coalesce: an ask appears once, in its latest state.
#
# The generation is durable in the ledger's SQLite and maintained by
# triggers, so it cannot report a change that did not commit. The kernel
# jumps it ahead by a gap at boot. Int64 because SQLite's INTEGER is i64.

interface LedgerEvents {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  onAsks @0 (generation :Int64, asks :List(AskSummary)) -> ();
}

# ============================================================================
# kj
# ============================================================================
# Wire shape for the ACP-facing kj command catalog.

struct KjCommand {
  name @0 :Text;
  description @1 :Text;
  inputHint @2 :Text;
  argvPrefix @3 :List(Text);
}

# ============================================================================
# The kernel interface
# ============================================================================
# World and Kernel — the RPC surface everything above exists to serve; last because it is built from the vocabulary above it.

interface World {
  # These ordinals never move, at a flag day either: a client built from any
  # older schema must reach `bindKernel` and read the version refusal.

  # Next free ordinal: 3. Never reuse or renumber an ordinal; retiring a method
  # leaves a `retiredNN @NN ();` stub.

  # Identity
  whoami @0 () -> (identity :Identity);

  retired1 @1 ();

  # `wireVersion` is the client's `kaijutsu_types::WIRE_VERSION`. A client
  # whose version differs is refused; a client that sends none sends 0, which
  # is below any real version. The kernel returns its own `wireVersion` so a
  # client can name both numbers in its error even when the kernel is older.
  bindKernel @2 (trace :TraceContext, wireVersion :UInt32)
      -> (kernel :Kernel, kernelId :Data, wireVersion :UInt32);
}

# ── Console assist ────────────────────────────────────────────────────────
# A person's private assist: a model in a child of their console proposes one
# operation, and only the person's own call approves it. The kernel answers
# these calls only for the owner's SSH key whose role is `user` in auth.db,
# read at the time of the call. A client calls them on demand; they are not
# part of connecting, subscribing or reconnecting.
# A client that cannot decode a result must treat the assist as unavailable.

enum ConsoleAssistRefusal {
  # The calling key's role is not `user`.
  notUserKey @0;
  # The calling principal does not own the console.
  notOwner @1;
  notConfigured @2;
  noModel @3;
  # A turn is running in the assist.
  busy @4;
  # The proposal belongs to an earlier epoch.
  stale @5;
  stopped @6;
  alreadyDecided @7;
  notAProposal @8;
  # The stored proposal no longer matches its digest.
  digestMismatch @9;
}

enum ConsoleProposalOutcome {
  done @0;
  failed @1;
  # The run started and its end was not recorded.
  unknown @2;
  denied @3;
}

struct CreateCollaborator {
  label @0 :Text;
  template @1 :Text;
}

# What the model proposed, as checked values. `effect` is the kernel's own
# description of what an allow does; it is not model text.
struct ConsoleProposal {
  askId @0 :Text;
  epoch @1 :UInt64;
  # The operation. Exactly one operation field is set; a client that finds
  # none it knows must treat the proposal as undecodable. A later operation
  # is a new field.
  createCollaborator @2 :CreateCollaborator;
  effect @3 :Text;
  undoHint @4 :Text;
}

struct ConsoleProposalResult {
  askId @0 :Text;
  outcome @1 :ConsoleProposalOutcome;
  detail @2 :Text;
}

struct ConsoleAssistResponding {
  model @0 :Text;
  epoch @1 :UInt64;
}

struct ConsoleAssistState {
  union {
    # The assist cannot be used by this caller or is not set up.
    unavailable @0 :ConsoleAssistRefusal;
    # Ready; names the model.
    idle @1 :Text;
    responding @2 :ConsoleAssistResponding;
    awaitingDecision @3 :ConsoleProposal;
    result @4 :ConsoleProposalResult;
    # Stopped; the epoch the stop ended.
    stopped @5 :UInt64;
  }
}

struct ConsoleAssistSubmitted {
  assistCtx @0 :Data;
  epoch @1 :UInt64;
}

struct ConsoleAssistSubmitResult {
  union {
    ok @0 :ConsoleAssistSubmitted;
    refused @1 :ConsoleAssistRefusal;
  }
}

struct ConsoleAssistDecided {
  askId @0 :Text;
  allowed @1 :Bool;
  outcome @2 :ConsoleProposalOutcome;
  detail @3 :Text;
  # The context an allowed collaborator proposal made; empty otherwise.
  createdCtx @4 :Data;
}

struct ConsoleAssistDecideResult {
  union {
    ok @0 :ConsoleAssistDecided;
    refused @1 :ConsoleAssistRefusal;
  }
}

struct ConsoleAssistStopped {
  epoch @0 :UInt64;
  abandonedAskIds @1 :List(Text);
  turnCancelled @2 :Bool;
}

struct ConsoleAssistStopResult {
  union {
    ok @0 :ConsoleAssistStopped;
    refused @1 :ConsoleAssistRefusal;
  }
}

interface Kernel {
  # Next free ordinal: 67. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # ==========================================================================
  # Liveness
  # ==========================================================================

  # Cheap liveness probe used by the client's reconnection FSM.
  # Returns the server-assigned kernel ID (so the client can detect a
  # silent rebind across kernel restart) and the kernel's wallclock at the
  # reply, as milliseconds and as nanoseconds since the Unix epoch. The
  # kernel's clock is the one timebase: a client samples its own clock
  # around the round trip and models its offset from these
  # Handler must not take any
  # per-context locks — this exists to detect liveness, not to validate
  # kernel state.
  ping @0 (trace :TraceContext) -> (kernelId :Data, serverTimeMs :UInt64, serverTimeNs :UInt64);

  # ==========================================================================
  # Shell (kaish REPL with block output)
  # ==========================================================================

  # Creates ToolCall (ToolKind::Shell) and ToolResult (ToolKind::Shell) blocks, streams output via BlockEvents
  shellExecute @1 (code :Text, contextId :Data, trace :TraceContext, userInitiated :Bool) -> (outcome :ShellExecuteOutcome);

  # The durable context cwd, by context id. Neither call reads or changes the
  # connection's joined context.
  getContextCwd @40 (contextId :Data, trace :TraceContext) -> (path :Text, found :Bool);

  setContextCwd @41 (contextId :Data, path :Text, trace :TraceContext) -> (success :Bool, error :Text);

  # ==========================================================================
  # VFS & mounts
  # ==========================================================================

  vfs @2 () -> (vfs :Vfs);

  # ==========================================================================
  # Tool execution
  # ==========================================================================

  getToolSchemas @3 (trace :TraceContext) -> (schemas :List(ToolSchema));

  # ==========================================================================
  # LLM operations & configuration (per-kernel multi-provider)
  # ==========================================================================

  prompt @4 (request :LlmRequest, trace :TraceContext) -> (promptId :Text);

  # ==========================================================================
  # Context management & lifecycle (ContextId = 16-byte UUIDv7 as Data)
  # ==========================================================================

  listContexts @5 (trace :TraceContext) -> (contexts :List(ContextHandleInfo));

  joinContext @6 (contextId :Data, instance :Text, trace :TraceContext) -> (contextId :Data);

  # Get this kernel's context ID and label
  getContextId @7 (trace :TraceContext) -> (id :Data, label :Text);

  # ── Label resolution ──

  # Resolve a label against the kernel database. Use it to decide whether to
  # attach, suffix or create: it also finds an archived context that
  # `listContexts` does not show after a restart, and it is one indexed lookup.
  # `found = false` means no context holds this label.
  resolveContextLabel @37 (label :Text, trace :TraceContext) -> (found :Bool, info :ContextHandleInfo);

  # ── Per-client durable view state ──
  # "Reopen the context this window was last looking at" on reconnect, keyed by
  # a stable per-installation client id.

  # Record the last-viewed context for `clientId`. Writing the same value again
  # is harmless.
  setLastContext @30 (clientId :Text, contextId :Text);

  # Read back the last-viewed context for `clientId`. `found = false` when no
  # view is on record for this client.
  getClientView @31 (clientId :Text) -> (contextId :Text, found :Bool);

  # ==========================================================================
  # Blocks: queries
  # ==========================================================================

  # Fetch blocks by query: all, byIds, or byFilter.
  #
  # `version` is the context's mutation counter **at the instant the blocks
  # were read** — both come from one guard, so no mutation can slip between
  # them. It is what joins a snapshot to the change feed: a client subscribes,
  # fetches here, then discards every buffered delivery at or below this
  # version and applies the rest. Without it
  # a client cannot tell whether a buffered append is already included, and
  # applying one twice corrupts the text.
  getBlocks @8 (contextId :Data, query :BlockQuery, trace :TraceContext) -> (blocks :List(BlockSnapshot), version :UInt64);

  # The revision of a context's block document, with no content: clients use it
  # for staleness and gap detection.
  getContextVersion @9 (contextId :Data, trace :TraceContext) -> (version :UInt64);

  # Whether a context has a turn executing right now. An agentic turn
  # alternates model block → tool_call(running) → tool_result(done) → model
  # block; between a tool result landing and the next model block appearing
  # is a live LLM round trip during which nothing is Running or Pending, so
  # block status alone cannot answer this. A frontend asks here instead of
  # inferring liveness from block state.
  turnInFlight @45 (contextId :Data, trace :TraceContext) -> (inFlight :Bool);

  # ==========================================================================
  # Blocks: subscriptions
  # ==========================================================================

  # Subscribe to block events with server-side filtering.
  # The server applies the filter before sending, reducing bandwidth and client
  # CPU during high-throughput streaming.
  subscribeBlocksFiltered @10 (callback :BlockEvents, filter :BlockEventFilter, instance :Text);

  # Subscribe to ONE context's change feed.
  #
  # Ordering with the snapshot matters and is the client's job: subscribe
  # FIRST, buffer what arrives, then `getBlocks` and read the version it
  # returns, discard every buffered delivery at or below that version, and
  # apply the rest in order. Fetching first loses an event that lands in the
  # gap; applying first corrupts the text; the version resolves the overlap.
  #
  # One subscription is one context, because the version is one context's
  # counter. Watching several means several subscriptions. The feed ends when
  # the observer capability is dropped — there is no unsubscribe call.
  subscribeContext @11 (contextId :Data, observer :ContextObserver, trace :TraceContext);

  # ==========================================================================
  # Blocks: mutation & curation
  # ==========================================================================

  # Set the excluded flag on a block (staging curation).
  setBlockExcluded @12 (contextId :Data, blockId :BlockId, excluded :Bool, trace :TraceContext) -> (ackVersion :UInt64);

  # Move a block to a new position. When `hasAfter` is true, `after` is
  # the block to land after; otherwise the block is parked at the
  # beginning of the document. Mirrors the `has_parent_id` idiom used
  # elsewhere in the schema.
  moveBlock @13 (contextId :Data, blockId :BlockId, hasAfter :Bool, after :BlockId, trace :TraceContext) -> (ackVersion :UInt64);

  # ==========================================================================
  # Blocks: timeline & lineage
  # ==========================================================================

  # ── RPC authoring ───────────────────────────────────────────────────────
  #
  # These let a client author blocks without being a storage replica. There is
  # no client-facing RPC for editing block text, so concurrent merge into kernel
  # documents cannot happen.
  #
  # A tool call and its result are independent: authoring is a reservation, not
  # a transaction. `authorBlock` is short and returns an id; the result arrives
  # later as its own `authorBlock` (parented to the call) plus a `completeBlock`
  # on the call. Concurrent tool calls share nothing but their own ids, and a
  # ToolCall at `running` is a legitimate pending state: the tool is still
  # running. A tool that needs serialization arranges it itself. Every tool
  # field is a first-class parameter.

  # Author one block. `principalId` must be the connection's own principal, or,
  # for a hook mirror, an agent-session id (`PrincipalId::for_agent_session`)
  # writing into the context the connection performs; any other value is
  # refused. A mirror's agent-session id names the agent that caused the block
  # and keeps naming it across process restarts.
  #
  # Empty `Data`/`Text` means absent: no `parentId` = root, no `afterId` =
  # append, no `toolName`/`toolInput` = not a tool block. `contentType` is the
  # MIME hint (empty = heuristic detection), matching `BlockSnapshot`.
  authorBlock @38 (
    contextId :Data,
    principalId :Data,
    role :Role,
    kind :BlockKind,
    status :Status,
    content :Text,
    contentType :Text,
    parentId :BlockId,
    hasParentId :Bool,
    afterId :BlockId,
    hasAfterId :Bool,
    toolName :Text,
    toolInput :Text,
    toolKind :ToolKind,
    hasToolKind :Bool,
    trace :TraceContext
  ) -> (blockId :BlockId, error :Text);

  # Move an already-authored block to a terminal state once its work
  # finishes. The other half of reserve-then-flow: whoever reserved the block
  # calls this whenever the result is ready, with no lock held in between and
  # no ordering relationship to any other tool call in flight.
  completeBlock @39 (
    contextId :Data,
    blockId :BlockId,
    status :Status,
    isError :Bool,
    exitCode :Int32,
    hasExitCode :Bool,
    trace :TraceContext
  ) -> (success :Bool, error :Text);

  # ==========================================================================
  # Turn control
  # ==========================================================================

  # Interrupt a context's turns.
  # immediate=false → soft interrupt (stop the agentic loop after the current tool turn).
  # immediate=true  → hard interrupt (abort the LLM stream and cancel the
  #                   turn's tool calls in flight).
  # A command started with `shellExecute` is not cancelled.
  # Returns success=false when context has no active interrupt state (i.e. nothing running).
  interruptContext @14 (contextId :Data, immediate :Bool, trace :TraceContext) -> (success :Bool);

  # Push channel: the server bridges the kernel's `TurnFlow` outcome bus onto
  # `TurnEvents` callbacks. Every turn announces — interactive prompts and
  # kernel-driven autonomous turns alike — carrying the structured stop reason
  # (`end_turn` / cancelled / `max_tokens` / `max_iterations`) that a client
  # cannot infer from block status at all.
  #
  # Kernel-wide, following `subscribeEditor`: no per-context filter parameter,
  # because the event names its own `contextId` and a client watching several
  # contexts should not need several subscriptions. Connection-scoped — the
  # bridge dies with the connection, no cross-connection dedupe.
  subscribeTurnEvents @36 (callback :TurnEvents);

  # ==========================================================================
  # Input document (compose draft per context)
  # ==========================================================================

  # Each context has a companion draft block for compose input — an ordinary
  # block at `Status::Draft`, one per (context, principal). Any participant
  # can read/write it. Submit snapshots it to a conversation block.

  # High-level edit: insert text at position, delete characters
  editInput @15 (contextId :Data, pos :UInt64, insert :Text, delete :UInt64, trace :TraceContext) -> (outcome :EditInputOutcome);

  # Full state fetch for join/reconnect recovery
  getInputState @16 (contextId :Data, trace :TraceContext) -> (content :Text, version :UInt64);

  # Atomic submit: read input, create block, clear input.
  # Mode is explicit — no prefix detection. `edge` is a null pointer (check
  # with the generated has_edge()) when the client sends none; the kernel
  # never guesses one.
  submitInput @17 (contextId :Data, mode :InputMode, trace :TraceContext, edge :InputEdge) -> (outcome :SubmitInputOutcome);

  # ==========================================================================
  # Drift (cross-context communication with provenance)
  # ==========================================================================

  # List staged drifts pending flush
  driftQueue @18 () -> (staged :List(StagedDriftInfo));

  # Cancel a staged drift by ID
  driftCancel @19 (stagedId :UInt64) -> (success :Bool);

  # ==========================================================================
  # Configuration
  # ==========================================================================

  # Config files (theme.toml, bindings.toml, mcp.toml, etc.) are ordinary host
  # files under /config, reached through the VFS. This RPC exists for a client
  # that has no `kj` context yet — bootstrap, before whoami — everything else
  # reads config the way it reads any other file.

  # Get config content
  getConfig @20 (path :Text) -> (content :Text, error :Text);

  # ==========================================================================
  # Peer roster
  # ==========================================================================

  # Peers are named roster entries (the TUI, MCP servers). A nick
  # belongs to the principal holding it: an attach under a held nick by a
  # different principal is refused, and only the owner detaches it. The same
  # principal re-attaching replaces its own entry. Nicks starting `audio/` are
  # reserved for `attachAudioNode`.

  # Attach a peer to this kernel's roster.
  attachPeer @21 (config :PeerConfig) -> (info :PeerInfo);

  # List all attached peers on this kernel.
  listPeers @22 () -> (peers :List(PeerInfo));

  # Detach every peer the caller holds under `nick`. Refused when another
  # principal holds it, and for `audio/` nicks (an audio node leaves when its
  # daemon disconnects).
  detachPeer @23 (nick :Text);

  # ==========================================================================
  # In-app editor sessions (the vi/edit builtin)
  # ==========================================================================

  # A kernel-owned vi session bound to the block that owns a path's text.
  # Session ids are global (no contextId needed); the path resolves the owner.
  # Renderers draw `editorState`/`subscribeEditor` and forward keys to
  # `editorKeys`. Edits mirror onto the block — rc/config permission errors
  # surface here loudly (crash over corruption).

  editorOpen @24 (path :Text, trace :TraceContext) -> (state :EditorState);
  # `yank` is set when the batch yanked (`y`, never a delete) and unset
  # otherwise; check with `hasYank`. Only the caller that sent the keys gets it.
  editorKeys @25 (sessionId :UInt64, keys :Text, trace :TraceContext) -> (state :EditorState, yank :EditorYank);
  editorState @26 (sessionId :UInt64, trace :TraceContext) -> (state :EditorState);
  editorSave @27 (sessionId :UInt64, trace :TraceContext) -> (state :EditorState);
  editorQuit @28 (sessionId :UInt64, trace :TraceContext) -> ();

  # Push channel: server streams editor state changes, including other writers' edits.
  subscribeEditor @29 (callback :EditorEvents);

  # Insert `text` at the session's cursor — a paste, not keystrokes:
  # `editorKeys`' notation cannot carry a literal `<`. Lands wherever the
  # cursor already is and leaves the session's mode untouched (insert stays
  # insert, normal stays normal); refuses with the state unchanged while the
  # `:` command line is open, reporting on `EditorState.message`.
  editorInsert @47 (sessionId :UInt64, text :Text, trace :TraceContext) -> (state :EditorState);

  # Apply the register writes a key made in this client's editor, in order,
  # to the caller's registers on the kernel. The kernel writes them to its
  # table, then sends each to the caller's other connections through
  # `EditorEvents.onRegisterWrite`. A write naming a register outside a-z,
  # 1-9 and -, or a failed table write, refuses them all.
  registersPut @53 (writes :List(RegisterWrite), trace :TraceContext) -> ();
  # The caller's text registers as the kernel holds them; an empty register
  # is left out.
  registersGet @54 (trace :TraceContext) -> (cells :List(RegisterCell));

  # ==========================================================================
  # Transport and time (tracks, MIDI capture/presence, clock estimates)
  # ==========================================================================

  # ── Tracks ──

  # Enumerate every track's live state, straight from the beat scheduler's
  # in-memory TrackState (see TrackInfo). Empty when no tracks exist or no
  # scheduler is wired (embedded/test kernels).
  listTracks @32 (trace :TraceContext) -> (tracks :List(TrackInfo));

  # Commit a captured-MIDI batch onto the track `contextId` is attached to: the
  # sink hears, collates on its musical timer and pushes; the kernel quantizes
  # to the track grid and lands one data-only block in the score context.
  # `mime` must be the MIDI_CAPTURE_MIME batch record. `casHash` "" = `payload`
  # carries the record inline; a non-empty `casHash` is rejected.
  commitCapture @33 (contextId :Data, mime :Text, payload :Data, casHash :Text, trace :TraceContext) -> (outcome :CommitCaptureOutcome);

  # One clock reference from an edge observer, the reverse of the BeatSync
  # push: the observed master's beat coordinate + tempo, stamped with
  # the observer's wallclock. ~2 Hz fire-and-forget; the kernel resolves the
  # sender's track and slaves it only when that track's clock is `modeled`
  # (`kj transport clock <track> modeled`). `source` is the observed ALSA
  # port ("client:port"), for logs/attribution.
  reportClockEstimate @34 (contextId :Data, beat :Float64, tempoBps :Float64, epochNs :UInt64, source :Text, trace :TraceContext) -> ();

  # ── Sink-fed MIDI presence ──

  # The sink matches, the kernel records. A sink watches platform hotplug,
  # matches port facts against the backend-neutral match strings in
  # /etc/midi/devices/<name>, and reports here; the kernel writes the report
  # into its EPHEMERAL /run/midi/<device> store as provenance-tagged facts
  # (source: "sink"). Not context-scoped: presence is a fact about the rig,
  # not about a conversation. `present` false is a first-class report (unplug)
  # — stale presence that lies is worse than none, so the sink says so rather
  # than going quiet. `backend` is the reporting sink's platform backend
  # ("alsa", "coremidi"); `epochNs` is its wallclock at observation, and a
  # report older than the one on file is dropped (latest timestamp wins).
  # No facade gate, as for `reportClockEstimate`: presence is
  # inert sensor data, and every player is inside the trust boundary.
  # `sinkHost` is the reporting sink's own name for its machine — display and
  # provenance only, so `kj midi list` can answer "live, but WHERE?" across a
  # rig. It is NEVER the key anything is reaped by: presence is bound to the
  # *connection* the report arrived on (the kernel attaches its own
  # per-connection id and drops every record attributed to a connection when
  # it dies), because a sink that crashes cannot send an unplug and cannot be
  # trusted to identify itself honestly either.
  reportMidiPresence @35 (device :Text, present :Bool, backend :Text, ports :List(MidiPortFact), epochNs :UInt64, trace :TraceContext, sinkHost :Text) -> ();

  # Kernel-wide: a ledger change can originate from any call path, so one
  # subscription serves every context. Pushes every ask changed after
  # `sinceGeneration`; pass the generation a `listAsks` returned. Delivery
  # coalesces within the change feed's latency budget
  # (`kaijutsu-server`'s `context_feed::FEED_BATCH_WINDOW`).
  subscribeLedgerEvents @44 (callback :LedgerEvents, sinceGeneration :Int64);

  # ==========================================================================
  # kj (context-addressed command execution)
  # ==========================================================================

  # Run one context-addressed kj invocation through the materialized kaish
  # builtin. argv excludes the leading "kj". Keeping argv structured prevents
  # command text from becoming an unintended general shell surface. The latch
  # fields carry the confirmation round trip.
  #
  # quiet: run the verb but author no blocks for it. For a client's own
  # bookkeeping, never for a player's command.
  executeKj @42 (contextId :Data, argv :List(Text), trace :TraceContext, quiet :Bool) -> (outcome :ExecuteKjOutcome);

  # ACP-facing command metadata. argvPrefix is the exact kj argv represented
  # by name; clients append parsed user arguments. The server owns curation so
  # every frontend observes the same loadout-aware surface.
  getKjCommandCatalog @43 (contextId :Data, trace :TraceContext) -> (commands :List(KjCommand));

  # ── Sink-fed audio inventory ──

  # An audio daemon's full inventory report: every ALSA endpoint and wire it
  # observes, plus its own plumbing client ids. Chatty and connection-bound,
  # the same shape as reportMidiPresence: no facade gate (inventory is inert
  # sensor data about the rig, every player is inside the trust boundary),
  # and attribution is stamped from the connection, never from anything the
  # daemon says about itself — a crashed daemon cannot send a final report,
  # so its inventory must not outlive the connection it arrived on. The
  # kernel projects the accepted report at
  # `/run/audio/<node-dir>/inventory.json`, overwriting `received_epoch_ns`
  # and `stale` with its own values before serving it — a daemon sends
  # `stale: false` and `received_epoch_ns: 0` because only the kernel knows
  # either. `revision` orders reports from the SAME connection (a report
  # with a revision no greater than the one on file is dropped); a report
  # from an OLDER connection than the one currently holding `node` cannot
  # replace or reap the newer one, mirroring reportMidiPresence's
  # connection-bound rule. `observedEpochNs` is the daemon's own wallclock
  # at observation, in the kernel's clock domain. The report is refused
  # unless `node` is `audio/<host>` and the connection's principal is the
  # live character of exactly that name, as for `attachAudioNode`.
  reportAudioInventory @46 (node :Text, revision :UInt64, observedEpochNs :UInt64, report :Data) -> ();

  # ── Client-declared MCP servers ──

  # Replace this connection's MCP servers for one context with `servers`;
  # an empty list withdraws them. The kernel starts each new or changed
  # server, grants it to that context alone (`*` never covers it), and
  # stops it when no connection declares it any more — including when the
  # declaring connection closes. Redeclaring an unchanged server keeps its
  # running process. Returns each server's broker instance id, in order.
  #
  # The servers run on the kernel host. The call takes the `user` key of the
  # person at the top of the context's supervisor chain, or a connection that
  # performs the context while its effective permissions include `exec`. A
  # refusal for that, or for the grant, comes back in `error` before any
  # server starts.
  #
  # On failure nothing changes and `error` names the server. `invalid` is
  # true when the declaration itself must change (a duplicate name, an
  # empty name or command, a name an mcp.toml server already holds) and
  # false when a server failed to start.
  declareContextMcpServers @48 (contextId :Data, servers :List(ContextMcpServer), trace :TraceContext)
      -> (instances :List(Text), error :Text, invalid :Bool);

  # ── The approval ledger (docs/approval-identity.md) ─────────────────────
  # No context: the ledger is kernel-wide, and the caller is the
  # connection's principal.

  # Asks matching `filter`, the ledger generation they were read at, and
  # how many matched before `limit`.
  listAsks @49 (filter :AskFilter, trace :TraceContext)
      -> (generation :Int64, asks :List(AskSummary), total :UInt64);

  # One ask's full record. `ask` is absent when no such ask exists.
  getAsk @50 (requestId :Text, trace :TraceContext) -> (ask :AskDetail);

  # Answer an ask as its assigned reviewer. Recorded in the ledger only;
  # no block is authored. `remember` absent: no standing rule.
  decideAsk @51 (requestId :Text, verdict :AskVerdict, remember :Remember, trace :TraceContext)
      -> (outcome :AskAnswerOutcome);

  # Reassign a pending ask. The assigned reviewer or the lineage root of the
  # ask's context may. An empty `to` names the next responsible character
  # above the current reviewer.
  escalateAsk @52 (requestId :Text, to :Data, trace :TraceContext)
      -> (outcome :AskAnswerOutcome);

  # ── Kernel-hosted kaish REPL sessions (Ctrl+Z) ──────────────────────────
  # Attach to (or create) the persistent kaish REPL associated with `contextId`.
  replAttach @55 (contextId :Data, clientLabel :Text, trace :TraceContext)
      -> (snapshot :ReplSnapshot);

  # Execute one kaish statement in a REPL session.
  replExec @56 (replId :UInt64, code :Text, trace :TraceContext)
      -> (reply :ReplExecReply);

  # Cancel any running foreground command in a REPL session without closing it.
  replInterrupt @57 (replId :UInt64, trace :TraceContext) -> (interrupted :Bool);

  # Replace a REPL session with a fresh shell while keeping its context binding.
  replReset @58 (replId :UInt64, trace :TraceContext) -> (snapshot :ReplSnapshot);

  # ── Audio node daemons ──────────────────────────────────────────────────

  # Register an audio daemon so `kj audio` verbs can reach it. `node` is
  # `audio/<host>` and must equal the name of the character the connection
  # authenticated as: the daemon's SSH identity IS its node. The kernel calls
  # `commands` only from its own audio verbs. `instance` is a unique-per-process
  # token; the same principal re-attaching an instance replaces its entry, a
  # new instance of the same node replaces the older ones (a restarted daemon
  # whose old connection is half open), and a stale connection's teardown
  # never removes the newer attach.
  attachAudioNode @59 (node :Text, instance :Text, commands :AudioNodeCommands)
      -> (info :PeerInfo);

  # ── Console assist ──────────────────────────────────────────────────────
  # The owner's own calls for their console assist. Each refuses unless the
  # connection's key has role `user` in auth.db now and the caller owns the
  # console; see the console assist header above.

  consoleAssistStatus @60 (consoleCtx :Data, trace :TraceContext)
      -> (state :ConsoleAssistState);

  consoleAssistSubmit @61 (consoleCtx :Data, text :Text, trace :TraceContext)
      -> (result :ConsoleAssistSubmitResult);

  consoleAssistDecide @62 (askId :Text, allow :Bool, trace :TraceContext)
      -> (result :ConsoleAssistDecideResult);

  consoleAssistStop @63 (consoleCtx :Data, trace :TraceContext)
      -> (result :ConsoleAssistStopResult);

  # ── Kernel Skills ───────────────────────────────────────────────────────
  # Markdown guides mounted at `/config/skills/<slug>/SKILL.md`. A skill is
  # data, never a tool. Both calls require the connection's authenticated
  # principal to hold authority over its joined active context; the catalog
  # is closed and never accepts filesystem paths.

  # Discoverable skill metadata, sorted by name. Content stays out until
  # `readSkill`; returns an error when the connection has no authorized active
  # context or the catalog cannot be read.
  listSkills @64 (trace :TraceContext) -> (skills :List(SkillMetadata));

  # One skill's Markdown, at most 64 KiB. `nameOrUri` must be an exact slug
  # from `listSkills` or its canonical `kj://skills/<slug>/SKILL.md`; any other
  # string is refused.
  readSkill @65 (nameOrUri :Text, trace :TraceContext) -> (content :Text);

  # ── Pull-based streaming text ───────────────────────────────────────────
  # Read streaming block text tails using opaque `gen` tokens and 0-based
  # Unicode scalar (`char`) offsets (`have`, `len`). When `waitMs > 0` and no
  # requested block has new text while at least one remains open, waits up to
  # `min(waitMs, 5000)` ms for the next delta or status change.
  readText @66 (contextId :Data, requests :List(TextReadRequest), waitMs :UInt64, trace :TraceContext)
      -> (slices :List(TextReadSlice), nextPollMs :UInt64);
}
