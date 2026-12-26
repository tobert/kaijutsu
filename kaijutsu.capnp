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
  # principal; submitting it flips this status rather than copying the text
  # into a new block, which is what makes submit incapable of losing what you
  # typed. Never hydrated, never counted as live work.
  draft @4;
  # Started, then stopped, and cannot advance without a decision from someone
  # else — distinct from `pending`, which never started. The gate is the one
  # producer: a call that recorded a durable ask and ran nothing settles here
  # rather than `error`, because an unanswered question is not a refusal.
  # Live work but not active work; never a source of turn liveness.
  # Ordinal appended, not inserted, so the rank in the Rust enum (which is
  # declaration order) and the wire value are deliberately different numbers.
  waiting @5;
}

# Block content type — 10 variants covering what a block *is*.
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

# One styled range over a block's STRIPPED content (docs/ansi-and-beyond.md).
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
  # nonce. Absent on non-reasoning and legacy/older-wire blocks.
  signature @39 :Text;
  hasSignature @40 :Bool;        # True if signature is set (distinguishes "" from unset)

  # Task lifecycle status (task blocks). "" falls back to "open" — same
  # "empty = default" convention as contentType (no dedicated capnp enum).
  taskStatus @41 :Text;

  # Styled spans + ingest provenance (docs/ansi-and-beyond.md). Empty list =
  # no spans; empty provenanceTransform = no provenance tag (the "empty =
  # unset" convention, like contentType/taskStatus). The byte-exact original
  # never rides the wire — `kj block original` reads it from the kernel.
  styleSpans @42 :List(StyleSpan);
  provenanceTransform @43 :Text;
  provenanceVersion @44 :UInt32;

  # Kernel-derived one-line summary of a completed Thinking block's text
  # (docs/issues.md, "Thinking folds to a summary line once the player has
  # moved on"). "" falls back to "none" — same "empty = unset" convention as
  # contentType/taskStatus. Display only: never fed back into hydration.
  summary @45 :Text;

  # The player's edge at submit time (docs/prompts.md, "The submit verb"):
  # the newest block a client had
  # shown, and how much of it if it was still streaming. Set on a user block
  # promoted from a draft that carried an edge; absent otherwise.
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
# NOT DTE-tracked (unlike content), so they ride this event and are applied
# directly to the client's store replica, independent of the text frontier.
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
  # Retired 2026-08-02 with the dead `compacted` block flag it filtered on.
  # Cap'n Proto ordinals must stay sequential, so the slot is kept — unread,
  # unwritten — rather than reused.
  unusedExcludeCompacted @6 :Bool;
  limit @7 :UInt32;
  maxDepth @8 :UInt32;
  parentId @9 :BlockId;
  hasParentId @10 :Bool;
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
  # phasor, docs/midi.md "The relative-lead timebase, analyzed"). Also a
  # directive — bypasses `matches_filter` like `renderCue`.
  beatSync @10;
  # Classified text changes (docs/change-feed.md). The kernel decides append
  # vs replace inside its mutation lock and publishes one of these instead of
  # opaque operation bytes (the raw-ops wire event these replaced was deleted
  # in the 2026-08-15 flag day). Filterable like any other block-level event.
  textAppended @11;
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

# Why a VFS operation refused, carried as a RESULT rather than thrown
# (`docs/error-chain.md`). POSIX semantics with a stable wire encoding: a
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
  # A `/r` client share's session is gone — somebody's laptop went away
  # (`docs/slash-r.md`). Distinct from `io`: the mount itself vanished.
  disconnected @12;      # ENOTCONN
  timedOut @13;          # ETIMEDOUT — the session may live; this op did not answer
  io @14;                # EIO, and anything with no better name
}

# Why a call was refused because of the CALLER'S STANDING — a gate verdict
# or a capability decision, carried as a RESULT rather than thrown
# (`docs/error-chain.md`). The transport cannot express this: capnp's error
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
  # Unused: `AskSummary.toolCallBlockId` carries it. A schema field cannot
  # be removed, so this one stays unset.
  toolCallBlockId @5 :BlockId;
  execSource @6 :Text;
  cwd @7 :Text;
  env @8 :List(AskEnv);
  # Absent while open, and on an ask that ended without an answer.
  decision @9 :AskDecision;
  redeemedAtMs @10 :Int64;
  hasRedeemedAt @11 :Bool;
  publicationAbandoned @12 :Text;
  # Each time the ask changed reviewer, oldest first.
  reassignments @13 :List(AskReassignment);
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
# The seven methods a gate or a capability can refuse. Each returns one of
# these instead of a bare value, so a refusal cannot be missed by a caller
# that forgot to check a flag: the union makes the match exhaustive.
#
# Method ordinals are unchanged — only the return TYPES moved.

struct ExecuteOutcome {
  union {
    ok @0 :UInt64;          # execId
    refused @1 :Refusal;
  }
}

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
# The context change feed (docs/change-feed.md)
# ============================================================================
#
# One ordered feed per context, replacing the thirteen separate `BlockEvents`
# methods and — the point of the exercise — the serialized diamond-types
# operations they carried. A client applies domain facts here; it never decodes
# a storage engine's encoding of them, and therefore never links a text engine.
#
# `BlockEvents` still exists while the clients migrate. It goes away with them,
# in a flag day; see the "Deleted by this change" table in the design.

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
# NEVER compare character counts to decide whether anything changed — a replace
# can keep the count, and ACP rendered corrupted text by making exactly that
# assumption.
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
    textAppended @4 :TextAppend;
    textReplaced @5 :TextReplace;
    statusChanged @6 :BlockStatusChange;
    collapsedChanged @7 :BlockFlagChange;
    excludedChanged @8 :BlockFlagChange;
    metadataChanged @9 :BlockMetadataChange;
    outputChanged @10 :BlockOutputChange;
    spansChanged @11 :BlockSpansChange;
  }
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
  # trades latency for fewer messages and docs/midi.md forbids that trade for
  # anything on the musical timebase.
  onContextChanged @0 (contextId :Data, events :List(ContextEvent),
                       version :UInt64);

  # This feed is over and was not resumable — the subscriber could not keep up,
  # or the server is going away. `deliveredVersion` is the last version this
  # observer was actually brought to. Do not patch forward from it: re-subscribe
  # and fetch a fresh snapshot with `getBlocks` (which returns its own version).
  onTerminated @1 (reason :SubscriptionEndReason, deliveredVersion :UInt64);
}

# Snapshot of a context version for timeline navigation
struct VersionSnapshot {
  version @0 :UInt64;         # Context version number
  timestamp @1 :UInt64;       # Unix millis when this version was created
  blockCount @2 :UInt32;      # Number of blocks at this version
  changeKind @3 :ChangeKind;
  changedBlockId @4 :BlockId; # The block that changed (if applicable)
}

# What changed at a given version
enum ChangeKind {
  blockAdded @0;
  blockDeleted @1;
  edit @2;
  statusChange @3;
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
  # sending one it knows is wrong (docs/change-feed.md). Nothing is wrong with
  # the client; recovery is the same refetch as any other ending.
  internalFault @3;
}

# ============================================================================
# Block events
# ============================================================================
# The BlockEvents push channel — superseded by the change feed above, still live until every client migrates.

# Callback for receiving block updates from server
#
# # Delivery contract (2026-08-05 backpressure rework)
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
# `subSeq` is 0 on a peer that predates the rework; treat 0 as "not reporting".
# Methods on the musical-time lane (`onRenderCue`, `onBeatSync`) count on their
# OWN sequence, because a missed beat is missed on purpose (docs/midi.md) and
# must not look like a hole in the block stream.
interface BlockEvents {
  # Next free ordinal: 13. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # `ops` is retired: the server always sends an empty list and no client
  # reads it. Removing the field renumbers `subSeq`, so it waits for a flag
  # day.
  onBlockInserted @0 (contextId :Data, block :BlockSnapshot, afterId :BlockId, hasAfterId :Bool, ops :Data, subSeq :UInt64);
  onBlockDeleted @1 (contextId :Data, blockId :BlockId, subSeq :UInt64);
  onBlockCollapsed @2 (contextId :Data, blockId :BlockId, collapsed :Bool, subSeq :UInt64);
  onBlockMoved @3 (contextId :Data, blockId :BlockId, afterId :BlockId, hasAfterId :Bool, subSeq :UInt64);
  onBlockStatusChanged @4 (contextId :Data, blockId :BlockId, status :Status, subSeq :UInt64);

  # Session control events (server → client)
  onContextSwitched @5 (contextId :Data, subSeq :UInt64);

  # Block excluded flag changed (staging curation)
  onBlockExcludedChanged @6 (contextId :Data, blockId :BlockId, excluded :Bool, subSeq :UInt64);

  # Scalar metadata changed (exit code, stderr, content type, …). Applied
  # directly to the client store — frontier-independent, so it survives a
  # reconnect even when text ops are gated behind a full resync.
  onBlockMetadataChanged @7 (contextId :Data, blockId :BlockId, metadata :BlockMetadata, subSeq :UInt64);

  # Structured output changed independently of block text. An absent output
  # pointer clears it; a present empty value remains structured output.
  onBlockOutputChanged @8 (contextId :Data, blockId :BlockId, output :OutputData, subSeq :UInt64);

  # Render a cue (docs/pcm.md, docs/midi.md "Render is a wire cue"). A kernel
  # directive (from `kj play`, later the track render seam), not a block change
  # — carried on this channel because it already fans out to every attached
  # client. `contextId` is the originating context (reserved for future
  # per-listener routing); the standalone slice forwards unconditionally.
  #
  # Musical-time lane: `subSeq` counts separately from the block stream and a
  # gap is legitimate — a stalled sink misses cues rather than replaying stale
  # ones.
  onRenderCue @9 (contextId :Data, cue :RenderCue, subSeq :UInt64);

  # A beat reference for the sink's continuous timebase (docs/midi.md "The
  # relative-lead timebase, analyzed"). Emitted at a low rate while a track's
  # clock rolls; the sink's phasor extrapolates the beats between and slews
  # toward each reference. Like onRenderCue, a directive that fans out to every
  # attached client, on the musical-time lane. `contextId` is the track's score
  # context (the same key onRenderCue uses), so a sink can associate a beat
  # with its track.
  onBeatSync @10 (contextId :Data, beatRef :BeatRef, subSeq :UInt64);

  # A bounded MIDI request/reply at one sink (docs/midi-next.md "SysEx: the
  # exchange pattern"). The FIRST round-trip member of this otherwise
  # fire-and-forget set: onRenderCue/onBeatSync push, this one *calls*. Cap'n
  # Proto is bidirectional and promise-returning, so the kernel asks a
  # specific sink a question and awaits its answer over the connection that
  # sink already holds.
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
  # - `payload` — complete MIDI bytes to send (a whole F0…F7 SysEx today).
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

  # THE LAG KICK. This subscription is over: the client could not drain its
  # per-subscriber queue fast enough, so the kernel terminated it rather than
  # let it keep a hole-punched view of the log (Amy, 2026-08-05: "I'd rather be
  # disconnected"). Sent best-effort with a short deadline, immediately before
  # the server tears the RPC connection down — so a client that never
  # implements this method still recovers, via the ordinary reconnect path,
  # just without knowing why.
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
# Renderer-facing state for the in-app vi editor (docs/vi.md).

# Renderer-facing snapshot of an in-app editor session (the vi/edit builtin).
# Carries everything a renderer draws; see docs/vi.md.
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
# same order hold the same text registers (docs/vi.md, "A kernel-owned
# register store").
struct RegisterWrite {
  union {
    yank @0 :Void;     # the unnamed register and "0 take the text
    delete @1 :Void;   # the unnamed register takes it; the delete ring
                       # when it holds a line break, "- otherwise
    named @2 :Text;    # one letter a-z: that register and the unnamed one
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
# A context's identity and metadata, plus staged and dead-lettered cross-context drift.

# A context within a kernel
struct Context {
  id @0 :Data;                    # 16-byte ContextId (UUIDv7)
  label @1 :Text;                 # Optional human-friendly name
}

# What the provider calls made about a context outside its turns have cost, for one role.
# The three figures read as `costMicros`, `costPricedCalls` and `costUnpricedCalls` do.
struct RoleCost {
  role @0 :Text;                  # "guardian", "judge", "replay" or "probe"
  micros @1 :UInt64;
  pricedCalls @2 :UInt64;
  unpricedCalls @3 :UInt64;
}

# Information about a registered context (used by listContexts, KernelInfo)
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
  contextType @12 :Text;          # UNUSED — always empty; do not repurpose. The facts below (performer @39 to isMcpSession @43) say what a context is
  concludedAt @13 :UInt64;        # 0 = not concluded, else Unix millis of the explicit `conclude` act
  liveStatus @14 :Status;         # live activity: running (working) / error (last turn failed) / else idle
  lastActivityAt @15 :UInt64;     # Unix millis of the most recent block append/mutation; 0 = never/unknown
  trackId @16 :Text;              # Track this context is attached to (empty = unattached; TrackIds are never empty)
  promotedAt @17 :UInt64;         # 0 = not promoted, else Unix millis of the promotion (preserved when moving a pin)
  demotedAt @18 :UInt64;          # 0 = not demoted, else Unix millis of the explicit push to the demoted ring
  pausedAt @19 :UInt64;           # 0 = not paused, else Unix millis of the explicit pause; gating deferred (`kj context pause`)

  # Context-window usage — the bottom-dock gauge's wire spine. Resolved
  # kernel-side from the SAME KernelDb::get_context_usage + the binding
  # slot's context window + shared percentage helper that
  # `kj context info --json` uses, so the two surfaces can never disagree.
  # `contextUsedTokens` is the LAST completed call's fill (input+output),
  # NOT a running total across turns — see `ContextUsageRow`.
  contextWindow @20 :UInt64;         # 0 = unknown (the binding slot holds no window, or no usage yet)
  contextUsedTokens @21 :UInt64;         # 0 = no usage yet (this context has never completed an LLM call)
  contextUsedPct @22 :Float32 = -1.0; # -1.0 = unknown (window unconfigured or no usage yet). This struct's
                                         # usual "0 = unknown" convention doesn't work here because 0.0 is a
                                         # legitimate value (a fresh context is genuinely 0% used), so -1.0 is
                                         # the dedicated sentinel — never clamped, never fabricated. The schema
                                         # default is -1.0 (not capnp's usual 0), so a builder that never calls
                                         # setContextUsedPct decodes as "unknown", never a false Some(0.0).

  # Background-process ambient state — the app's visibility into
  # `background_exec.rs`'s host-process registry (docs/issues.md
  # "Background shell + process management"). Kernel-derived from
  # `BackgroundRegistry::summary_by_context`, scoped to exactly the
  # processes THIS context started (same isolation the
  # `list_background_processes`/`read_background_output`/
  # `kill_background_process` MCP tools already enforce). This is the
  # aggregate ambient signal for a human glancing at the dock, not the
  # per-process detail those tools return.
  backgroundRunningCount @23 :UInt32;           # 0 = none running right now
  backgroundOldestRunningStartedAt @24 :UInt64; # Unix ms of the OLDEST still-running process; 0 = nothing running
  backgroundLastFinishedAt @25 :UInt64;         # Unix ms the most-recently-finished process ended; 0 = none finished yet
                                                 # (including one that finished >DEFAULT_RETENTION ago and was reaped —
                                                 # the registry's own forgetting is this field's natural TTL)
  backgroundLastFinishedStatus @26 :Text;       # "exited"/"killed" for the process backgroundLastFinishedAt describes;
                                                 # empty = none finished yet
  backgroundLastExitCode @27 :Int32 = -1;       # exit code for an "exited" finish; -1 sentinel = "killed" or none
                                                 # (real exit codes, incl. 128+signal, are never negative — see
                                                 # background_exec.rs's exit_code_from_status)

  # UNUSED — always empty; do not repurpose. A context's model comes from its
  # own slots, and no cast exists to name.
  castLabel @28 :Text;

  # Advisory hostname the registering client self-reported (`kj session
  # attach --host`) — set ONCE at creation, never overwritten on a later
  # resume/attach from a different machine (mirrors `createdAt`/`createdBy`:
  # an origin fact, not a "last seen from" one). Empty = unknown: a creation path
  # with no client to ask (genesis bootstrap, fork), or a pre-migration row.
  # Shared-trust model — this is observability, not auth; the server trusts
  # the client's self-report (docs/issues.md "cc-* hook re-registration
  # mints a new context per MCP relaunch"). `kj context info`/`list` render
  # empty as "-".
  originHost @29 :Text;

  # Durable working directory (`context_shell.cwd`, `kj/context_shell.rs`) —
  # the same fact `getContextCwd`/`setContextCwd` read and write, carried
  # here so a listing caller (ACP's `session/list`, `kj context list`) never
  # has to loop a per-context RPC just to learn it. Empty = none recorded
  # (a context nobody has run a shell command against yet), same
  # absence-is-the-wire-sentinel convention as `castLabel`/`originHost`
  # above.
  cwd @30 :Text;

  # Cache health (docs/tui.md "Cache health") — the rest of `ContextUsageRow`
  # (`kernel_db.rs`) not already carried by `contextWindow`/`contextUsedTokens`
  # above. Resolved from the SAME `KernelDb::get_context_usage` row, so a
  # listing caller never has to loop a per-context RPC for it. 0 = unknown/
  # none on every field below — never a guessed value.
  lastCallAt @31 :UInt64;       # Unix MILLISECONDS `context_usage.updated_at` of the last completed call; 0 = never
  cacheReadTokens @32 :UInt64;  # `context_usage.cache_read_tokens` of the last completed call
  cacheWriteTokens @33 :UInt64; # `context_usage.cache_write_tokens` of the last completed call
  cacheTtlSecs @34 :UInt64;     # TTL the last call's cache breakpoints actually chose, in seconds
                                 # (300 ephemeral, 3600 extended, longest wins when mixed); 0 = the
                                 # provider/request declared no cache TTL (DeepSeek, a local model,
                                 # or a request with no breakpoints)
  inputTokens @35 :UInt64;      # `context_usage.input_tokens`: the last call's whole prompt, cache reads and
                                 # writes included for every provider; `contextUsedTokens` is this plus the
                                 # completion. The cache share's denominator. 0 = unknown/none
  # What this context's turns have cost (`kj price`, `pricing.rs`): micro-dollars over the calls a
  # price covered, and how many calls were and were not priced. A call is unpriced when no price was
  # in force when its turn started or the price lacks a rate the call needed. Both counts 0 = the
  # context has no recorded calls; priced 0 with unpriced > 0 = every call's cost is unknown.
  costMicros @36 :UInt64;
  costPricedCalls @37 :UInt64;
  costUnpricedCalls @38 :UInt64;

  # What the context is, read from its performer and the character pointers
  # (docs/character.md, "A person, the console, MCP sessions, the judge").
  # Clients decide from these, never from a label.
  performer @39 :Text;          # The performer's name; empty = the context has no performer
  performedByPerson @40 :Bool;  # The performer is a root character (a person): no model turns, the draft runs as shell
  isRootConsole @41 :Bool;      # Some character's `root_ctx` names this context
  isConsole @42 :Bool;          # Some character's `console_ctx` names this context
  isMcpSession @43 :Bool;       # The parent (`parentId`) is the MCP hub some character's `mcp_hub_ctx` names

  # Live context HUD telemetry and posture (`kaijutsu_types::ContextHud`).
  # 0 / -1.0 / empty = absent or off, matching the sentinels above.
  isCouncilBackend @44 :Bool;
  heldRefusal @45 :Bool;
  controlCount @46 :UInt32;
  decideProgram @47 :Text;
  gateLabel @48 :Text;
  bumpStreak @49 :UInt32;
  bumpLimit @50 :UInt32;
  lastBumpFlavor @51 :Text;
  judgingTool @52 :Text;
  judgingStartedAt @53 :UInt64;
  vibe @54 :Text;
  councilPhase @55 :Text;
  councilTps @56 :Float32 = -1.0;
  councilTtftMs @57 :UInt32;
  councilEntropy @58 :Text;
  modelEffort @59 :Text;  # Effort configured on the context's model slot. Empty when unset.
  turnInFlight @60 :Bool;  # An accepted turn is queued or running.
  sideCosts @61 :List(RoleCost);  # Cost outside the context's turns, by role; not part of `costMicros`. Empty = no such calls.
  pinnedSlot @62 :Int8 = -1;  # Reserved roster digit 0–9; -1 = no pin, including older servers.
}

struct PresetInfo {
  id @0 :Data;                    # 16-byte PresetId (UUIDv7)
  label @1 :Text;
  description @2 :Text;

  # A preset holds fork filters and names no model. capnp ordinals are dense
  # and never renumbered, so the fields that once named one stay DECLARED but
  # UNUSED (the server never sets them; always empty on the wire).
  provider @3 :Text;  # UNUSED — always empty; do not repurpose
  model @4 :Text;     # UNUSED — always empty; do not repurpose
  castLabel @5 :Text; # UNUSED — always empty; do not repurpose
}

struct SimilarContext {
  contextId @0 :Data;   # 16-byte ContextId
  score @1 :Float32;    # Cosine similarity, clamped to [0.0, 1.0]
  label @2 :Text;       # Optional context label
}

struct ContextCluster {
  clusterId @0 :UInt32;
  contextIds @1 :List(Data);  # List of 16-byte ContextIds
  label @2 :Text;             # Kernel-synthesized cluster label (e.g. top shared keyword); empty if none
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

# A staged drift that exceeded its retry budget or whose target dropped
# out of the drift router. Mirrors `kaijutsu_kernel::drift::StagedDrift`.
struct DeadLetter {
  id @0 :UInt64;
  sourceCtx @1 :Data;
  targetCtx @2 :Data;
  content @3 :Text;
  sourceModel @4 :Text;       # empty when not known
  hasSourceModel @5 :Bool;
  driftKind @6 :Text;
  createdAt @7 :UInt64;
  retryCount @8 :UInt32;
}

# ============================================================================
# Music and time
# ============================================================================
# Wire types for the render-cue / beat-sync musical timebase (docs/midi.md) and live track state.

# A render directive crossing the seam to an off-box sink (docs/midi.md
# "Render is a wire cue"; docs/pcm.md "How it converges"). Mirrors
# kaijutsu_audio::RenderCue: mime-keyed symbolic content (or a CAS hash the
# sink resolves), scheduled at receipt + lead. Generalizes the slice-3
# play-now audio directive — audio samples, clip records, MIDI, and ABC all
# ride this one struct and the sink dispatches on `mime`.
struct RenderCue {
  mime @0 :Text;          # dispatch key: audio/wav, audio/midi, text/vnd.abc, …
  leadNanos @1 :UInt64;   # relative schedule lead; sink fires at receipt+lead. 0 = now.
  union {
    inline @2 :Data;      # inline symbolic content / tiny sample bytes
    casHash @3 :Text;     # hex ContentHash — resolved from CAS at the sink
  }
  # Sender wallclock (ns since UNIX_EPOCH) at emission — mirrors BeatRef.epochNs
  # below (phase-align Slice 2). 0 = unstamped (an old peer, or a synthetic cue
  # with no meaningful emission instant, e.g. a RENDER_FLUSH directive). A sink
  # back-dates `leadNanos` by however old the cue reads on receipt, so per-cue
  # transfer latency can't walk the render out of phase with the click
  # (`docs/midi.md`).
  epochNs @4 :UInt64;
  # The beat coordinate this cue is placed at (1 tick == 1 beat; see
  # `docs/midi.md`, "The one timebase"), stamped by the kernel for a
  # track-committed cell (phase-align Slice 2). Unset for directive cues with
  # no track/beat association (transport flush, kj play's play-now, the
  # PREPARE_MIME cache-warm directive) — those always dispatch immediately
  # regardless of a sink's clock mode.
  onsetBeat @5 :Float64;
  hasOnsetBeat @6 :Bool;  # True if onsetBeat is set (distinguishes 0.0 from unset)
}

# A low-rate beat reference for a sink's continuous local timebase (docs/midi.md
# "The relative-lead timebase, analyzed"). Mirrors kaijutsu_audio::BeatRef: the
# fractional beat coordinate at emission plus the tempo, PLUS the sender's
# wallclock at emission (epochNs) — mirroring reportClockEstimate's epochNs
# (the reverse-direction ClockEstimate path this mirrors forward). The sink
# back-dates each reference to its own emission instant (BeatRef::backdated_at)
# rather than folding every buffered reference at one receipt-time now — a
# delivery flood (refs queued behind a turn's streamed output) would otherwise
# walk the phasor several beats. epochNs == 0 means unstamped (an old peer) —
# the sink falls back to receipt time, the old behavior. The phasor still never
# hard-resyncs: a fresh reference nudges it, it doesn't snap.
struct BeatRef {
  beat @0 :Float64;       # fractional beat coordinate at emission; integers are onsets
  tempoBps @1 :Float64;   # tempo in beats per second (120 BPM == 2.0)
  epochNs @2 :UInt64;     # sender wallclock (ns since UNIX_EPOCH) at emission; 0 = unstamped
}

# One MIDI port as a reporting sink sees it (docs/midi-next.md "Presence is
# sink-fed"). Backend-neutral by construction: `name` is the port's display
# name — what profile match strings match on — and `address` is the backend's
# own handle for it ("client:port" under ALSA, a unique id under CoreMIDI),
# opaque to the kernel and carried for logs/disambiguation only. No ALSA
# client numbers ever reach a profile.
struct MidiPortFact {
  name @0 :Text;
  address @1 :Text;
}

# Live state of one track (a clock domain: named cadence + score + attached
# contexts — docs/tracks.md). Answered from the beat scheduler's IN-MEMORY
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
# Kernel configuration
# ============================================================================
# Kernel identity, mount policy, and timeout defaults.

struct KernelInfo {
  id @0 :Data;                    # 16-byte KernelId (UUIDv7)
  name @1 :Text;
  userCount @2 :UInt32;
  agentCount @3 :UInt32;
  contexts @4 :List(ContextHandleInfo);
}

struct KernelConfig {
  name @0 :Text;
  mounts @1 :List(MountSpec);
}

# Kernel-wide timeout policy. Mirrors `kaijutsu_types::TimeoutPolicy`.
# Wire form is millis (UInt64); Rust side uses `Duration`.
struct TimeoutPolicy {
  kaishRequestTimeoutMs @0 :UInt64;
  rcScriptTimeoutMs @1 :UInt64;
  hookBodyTimeoutMs @2 :UInt64;
  initScriptTimeoutMs @3 :UInt64;
  llmRequestTimeoutMs @4 :UInt64;
  llmIdleTimeoutMs @5 :UInt64;
  mcpConnectTimeoutMs @6 :UInt64;
  mcpCallTimeoutDefaultMs @7 :UInt64;
}

# ============================================================================
# VFS and mounts
# ============================================================================
# The virtual filesystem's wire types and its RPC interface.

struct MountSpec {
  path @0 :Text;           # e.g. "/mnt/kaijutsu"
  source @1 :Text;         # e.g. "~/src/kaijutsu" or "kernel://other"
  writable @2 :Bool;
}

struct MountInfo {
  path @0 :Text;
  readOnly @1 :Bool;
}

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
  generation @6 :UInt64;       # Content version — the coherence primitive
                                # (kernel FileAttr::generation). A client
                                # compares this, not mtimeSecs/mtimeNanos, to
                                # decide whether to re-read; 0 means unknown.
                                # A host-backed file has no counter, so
                                # LocalBackend derives it from mtime-nanos:
                                # equal means unchanged, but a deliberately
                                # rewound mtime moves it backwards.
}

struct DirEntry {
  name @0 :Text;
  kind @1 :FileType;
}

struct SetAttr {
  size @0 :UInt64;             # 0 = not set (use hasSize)
  hasSize @1 :Bool;
  perm @2 :UInt32;
  hasPerm @3 :Bool;
  mtimeSecs @4 :UInt64;
  hasMtime @5 :Bool;
}

struct StatFs {
  blocks @0 :UInt64;
  bfree @1 :UInt64;
  bavail @2 :UInt64;
  files @3 :UInt64;
  ffree @4 :UInt64;
  bsize @5 :UInt32;
  namelen @6 :UInt32;
}

# One node of a recursive `Vfs.snapshot` walk — the FSN world's stage-0/1
# kernel plumbing (docs/scenes/vfs.md "Kernel plumbing: enumeration +
# fsnotify"). Self-recursive via `children`; capnp handles this natively
# (a List(SnapshotNode) is a pointer, no size-upfront problem).
struct SnapshotNode {
  name @0 :Text;
  kind @1 :FileType;
  size @2 :UInt64;
  mtimeSecs @3 :UInt64;        # Seconds since UNIX epoch
  childCount @4 :UInt32;       # Real child count, even when `children` is cut by depth/cap
  ignored @5 :Bool;            # gitignore CLASSIFICATION — metadata, never a filter; the
                                # world renders ignored entries, just differently (target/ is
                                # not skipped, it "fractures and glows its district")
  generation @6 :UInt64;       # Per-directory listing-generation stamp; 0 for files
  children @7 :List(SnapshotNode);
  truncatedHere @8 :Bool;      # This node's children were cut (depth or entry cap)
  denied @9 :Bool;             # The walk was REFUSED here (permission denied on the
                               # listing/attributes) — distinct from truncatedHere: a cut
                               # is the walker's budget, a denial is the filesystem saying
                               # no, rendered as a seam rather than failing the walk
}

struct VfsActivityEntry {
  # path is normalized MountTable form: absolute, /-rooted, no trailing slash —
  # the SAME namespace and format as Vfs.snapshot paths and the app's listing keys.
  path @0 :Text;
  total @1 :UInt64;      # ABSOLUTE monotonic activity total since kernel boot
  generation @2 :UInt64; # the dir's current listing-generation (stale-listing detection)
}

# Push channel for the activity digest stream: per-directory heat (content +
# structure mutations), delivered as absolute totals so a missed/dropped
# digest self-heals on the next tick (see kaijutsu-kernel's vfs/activity.rs
# for the full lossy-safe reasoning).
interface VfsActivityEvents {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # Lossy-safe: totals are absolute state snapshots, never deltas.
  onActivityDigest @0 (entries :List(VfsActivityEntry), globalTotal :UInt64);
}

interface Vfs {
  # Next free ordinal: 18. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # Thirteen methods retired: general filesystem access over this interface
  # was superseded by SFTP (`docs/sftp.md`), which is how every remote
  # filesystem consumer reaches the VFS now. They had no caller. The ones
  # that remain are the ones a client actually uses.
  retired0 @0 ();
  retired1 @1 ();

  # `error` is `ok` on success. A refused read is a RESULT, not a transport
  # fault: a read-only mount or an unreadable directory is the filesystem
  # answering, and the caller must be able to tell it from a broken
  # connection without reading prose (`docs/error-chain.md`).
  #
  # Zero-length `data` with `error = ok` is EOF, unchanged. A short read is
  # not EOF — the next request resumes at the advanced offset.
  read @2 (path :Text, offset :UInt64, size :UInt32)
      -> (data :Data, error :VfsErrorKind);

  retired3 @3 ();

  # Writing
  write @4 (path :Text, offset :UInt64, data :Data) -> (written :UInt32);
  create @5 (path :Text, mode :UInt32) -> (attr :FileAttr);
  retired6 @6 ();
  retired7 @7 ();
  retired8 @8 ();
  retired9 @9 ();
  retired10 @10 ();
  retired11 @11 ();
  retired12 @12 ();
  retired13 @13 ();
  retired14 @14 ();
  retired15 @15 ();

  # FSN world stage-0/1 plumbing (docs/scenes/vfs.md). Recursive listing walk
  # with generation stamps, VFS-mediated (never touches the host filesystem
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
  snapshot @16 (path :Text, depth :UInt32, maxEntries :UInt32)
      -> (root :SnapshotNode, generation :UInt64, truncated :Bool);

  # Attributes only, no data — lets a client compare `attr.generation`
  # against a cached value and skip a `read` entirely when it hasn't moved
  # (`docs/issues.md`, "The wire `FileAttr` carries no `generation`"). A
  # refused lookup is a transport fault here (unlike `read`'s `VfsErrorKind`
  # result): the only caller (a coherence poll) has no fallback path that
  # would benefit from a distinguishable refusal today, and stat calls are
  # rare enough that this can grow a result type later if that changes.
  getattr @17 (path :Text) -> (attr :FileAttr);
}

# ============================================================================
# LLM
# ============================================================================
# Per-kernel multi-provider LLM request/response and configuration types.

struct LlmRequest {
  content @0 :Text;       # The prompt text
  retiredModel @1 :Text;  # UNUSED — always empty; do not repurpose. A turn runs on the model its context's binding gives it
  contextId @2 :Data;     # 16-byte ContextId — target context for response blocks
  inputSource @3 :Text;   # Optional input origin/modality (e.g. "android-speech"); empty = normal typed input
}

struct Completion {
  text @0 :Text;
  displayText @1 :Text;
  kind @2 :CompletionKind;
}

enum CompletionKind {
  command @0;
  path @1;
  variable @2;
  keyword @3;
}

# ============================================================================
# Tools
# ============================================================================
# Generic tool-call vocabulary — not MCP-specific; see the MCP section below for that protocol's own types.

struct ToolInfo {
  name @0 :Text;
  description @1 :Text;
}

struct ToolSchema {
  name @0 :Text;
  description @1 :Text;
  inputSchema @2 :Text;  # JSON Schema for params
  category @3 :Text;
}

# Tool filter mode — controls which tools are available
struct ToolFilterConfig {
  union {
    all @0 :Void;                 # All tools available
    allowList @1 :List(Text);     # Only these tools available
    denyList @2 :List(Text);      # All except these tools available
  }
}

# ============================================================================
# Shell and output
# ============================================================================
# kaish structured output types and the KernelOutput push channel.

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

struct HistoryEntry {
  id @0 :UInt64;
  code @1 :Text;
  timestamp @2 :UInt64;
}

# Result from shell command execution (matches kaish ExecResult)
struct ShellExecResult {
  code @0 :Int64;           # Exit code (0 = success)
  ok @1 :Bool;              # Convenience: code == 0
  stdout @2 :Data;          # Raw bytes (may be binary — images, serialized blobs, etc.)
  stderr @3 :Text;          # Always text (diagnostics, warnings)
  data @4 :ShellValue;      # Parsed result value (structured)
  outputData @5 :OutputData; # Structured output for tables/trees
}

# Shell variable value (mirrors kaish ast::Value)
struct ShellValue {
  union {
    null @0 :Void;
    bool @1 :Bool;
    int @2 :Int64;
    float @3 :Float64;
    string @4 :Text;
    json @5 :Text;       # serde_json::Value serialized
    blob @6 :Text;       # LEGACY: kaish dropped Value::Blob in 0.9; never produced now
    bytes @7 :Data;      # inline binary (kaish Value::Bytes) — raw bytes on wire
  }
}

# Shell variable name + value pair
struct ShellVar {
  name @0 :Text;
  value @1 :ShellValue;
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

struct KernelOutputEvent {
  execId @0 :UInt64;
  event @1 :OutputEvent;
}

struct OutputEvent {
  union {
    stdout @0 :Text;
    stderr @1 :Text;
    exitCode @2 :Int32;
    structured @3 :OutputData;  # Structured output
  }
}

interface KernelOutput {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  onOutput @0 (event :KernelOutputEvent);
}

# ============================================================================
# Peers
# ============================================================================
# Named roster entries for attached clients (the app, TUI, MCP servers). The
# kernel never calls a peer back: a peer is presence, not an endpoint.

# Configuration for attaching a peer.
struct PeerConfig {
  nick @0 :Text;              # Stable role (e.g. "kaijutsu-app"); shared across windows of one principal.
  instance @1 :Text;          # Unique-per-process token (a UUID the peer mints once), so two
                              # windows of the same nick coexist. Empty → keyed by nick (back-compat).
}

# Information about an attached peer.
struct PeerInfo {
  nick @0 :Text;
  attachedAt @1 :UInt64;      # Unix timestamp ms
}

# Retained so `attachPeer` keeps its parameter list. The kernel drops the
# capability on receipt and never invokes it.
interface PeerCommands {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  retired0 @0 ();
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
# MCP (Model Context Protocol) Types
# ============================================================================

struct McpServerInfo {
  name @0 :Text;              # Server name
  protocolVersion @1 :Text;   # MCP protocol version
  serverName @2 :Text;        # Server's reported name
  serverVersion @3 :Text;     # Server's reported version
  tools @4 :List(McpToolInfo);
}

struct McpToolInfo {
  name @0 :Text;              # Tool name (e.g., "git_status")
  description @1 :Text;       # Tool description
  inputSchema @2 :Text;       # JSON Schema for parameters
}

struct McpResource {
  uri @0 :Text;               # Resource URI (e.g., "file:///path/to/file")
  name @1 :Text;              # Resource name
  description @2 :Text;       # Optional description
  mimeType @3 :Text;          # Optional MIME type
  hasDescription @4 :Bool;    # True if description is set
  hasMimeType @5 :Bool;       # True if mimeType is set
}

struct McpResourceContents {
  uri @0 :Text;               # Resource URI
  mimeType @1 :Text;          # MIME type of content
  hasMimeType @2 :Bool;       # True if mimeType is set
  union {
    text @3 :Text;            # Text content
    blob @4 :Data;            # Binary content (base64 on wire)
  }
}

# Callback interface for receiving MCP resource events from the server
interface ResourceEvents {
  # Next free ordinal: 2. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # Called when a resource's content is updated
  onResourceUpdated @0 (server :Text, uri :Text, contents :McpResourceContents, hasContents :Bool);
  # Called when a server's resource list changes (resources added or removed)
  onResourceListChanged @1 (server :Text, resources :List(McpResource), hasResources :Bool);
}

# MCP Root — workspace directory advertised to servers
struct McpRoot {
  uri @0 :Text;              # file:// URI for the root
  name @1 :Text;             # Optional display name
  hasName @2 :Bool;
}

# MCP Prompt — reusable prompt template from a server
struct McpPrompt {
  name @0 :Text;             # Prompt identifier
  title @1 :Text;            # Optional display title
  hasTitle @2 :Bool;
  description @3 :Text;      # Optional description
  hasDescription @4 :Bool;
  arguments @5 :List(McpPromptArgument);
}

struct McpPromptArgument {
  name @0 :Text;             # Argument name
  title @1 :Text;            # Optional title
  hasTitle @2 :Bool;
  description @3 :Text;      # Optional description
  hasDescription @4 :Bool;
  required @5 :Bool;         # Whether the argument is required
}

struct McpPromptMessage {
  role @0 :Text;             # "user" or "assistant"
  content @1 :Text;          # Message content
}

# MCP Progress — updates during long-running operations
struct McpProgress {
  server @0 :Text;           # Server name
  token @1 :Text;            # Progress token
  progress @2 :Float64;      # Current progress value
  total @3 :Float64;         # Total value if known
  hasTotal @4 :Bool;
  message @5 :Text;          # Human-readable message
  hasMessage @6 :Bool;
}

interface ProgressEvents {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  onProgress @0 (progress :McpProgress);
}

# MCP Elicitation — server requests user input
struct McpElicitationRequest {
  requestId @0 :Text;        # Unique request ID
  server @1 :Text;           # Server name
  message @2 :Text;          # Message to display
  schema @3 :Text;           # JSON Schema for response validation
  hasSchema @4 :Bool;
}

struct McpElicitationResponse {
  action @0 :Text;           # "accept", "decline", or "cancel"
  content @1 :Text;          # JSON response data
  hasContent @2 :Bool;
}

interface ElicitationEvents {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  onRequest @0 (request :McpElicitationRequest) -> (response :McpElicitationResponse);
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
  # Next free ordinal: 2. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  retired0 @0 ();
  onAsks @1 (generation :Int64, asks :List(AskSummary)) -> ();
}

# MCP Completion — argument value suggestions
struct McpCompletionResult {
  values @0 :List(Text);     # Suggested completions
  total @1 :UInt32;          # Total available if known
  hasTotal @2 :Bool;
}

# MCP Logging — log messages from servers
struct McpLogMessage {
  server @0 :Text;           # Server name
  level @1 :Text;            # Log level (error, warn, info, debug)
  logger @2 :Text;           # Logger name
  hasLogger @3 :Bool;
  data @4 :Text;             # JSON log data
}

interface LoggingEvents {
  # Next free ordinal: 1. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  onLog @0 (log :McpLogMessage);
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
  # Next free ordinal: 3. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # Identity
  whoami @0 () -> (identity :Identity);

  # Kernel management
  listKernels @1 () -> (kernels :List(KernelInfo));
  # `wireVersion` is the client's `kaijutsu_types::WIRE_VERSION`. An old
  # client that predates this field sends capnp's struct default (0), which
  # is below any real version and is refused — this is what makes the
  # handshake a hard flag day rather than a silent downgrade. The kernel
  # returns its own `wireVersion` in the results so a client can name both
  # numbers in its error even when the kernel is the older side. See
  # docs/issues.md, "The ACP binary can silently outlive a wire change".
  bindKernel @2 (trace :TraceContext, wireVersion :UInt32)
      -> (kernel :Kernel, kernelId :Data, wireVersion :UInt32);
}

# ── Console assist ────────────────────────────────────────────────────────
# A person's private assist: a model in a child of their console proposes one
# operation, and only the person's own call approves it. The kernel answers
# these calls only for the owner's SSH key whose role is `user` in auth.db,
# read at the time of the call. A client calls them on demand; they are not
# part of connecting, subscribing or reconnecting. A kernel without the
# methods answers Unimplemented, which the client reports as an old kernel.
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
  # Next free ordinal: 124. Ordinals are dense and permanent — never
  # reuse one, and never renumber outside a flag day; retiring a method
  # leaves a `retiredNN @NN ();` stub instead.

  # ==========================================================================
  # Kernel info & liveness
  # ==========================================================================

  getInfo @0 (trace :TraceContext) -> (info :KernelInfo);

  # Cheap liveness probe used by the client's reconnection FSM.
  # Returns the server-assigned kernel ID (so the client can detect a
  # silent rebind across kernel restart) and the kernel's wallclock at the
  # reply, as milliseconds and as nanoseconds since the Unix epoch. The
  # kernel's clock is the one timebase: a client samples its own clock
  # around the round trip and models its offset from these
  # (docs/midi.md, "The one timebase"). Handler must not take any
  # per-context locks — this exists to detect liveness, not to validate
  # kernel state.
  ping @1 (trace :TraceContext) -> (kernelId :Data, serverTimeMs :UInt64, serverTimeNs :UInt64);

  # ==========================================================================
  # kaish execution
  # ==========================================================================

  execute @2 (code :Text, trace :TraceContext) -> (outcome :ExecuteOutcome);

  interrupt @3 (execId :UInt64, trace :TraceContext);

  complete @4 (partial :Text, cursor :UInt32, trace :TraceContext) -> (completions :List(Completion));

  subscribeOutput @5 (callback :KernelOutput);

  getCommandHistory @6 (limit :UInt32, trace :TraceContext) -> (entries :List(HistoryEntry));

  # ==========================================================================
  # Shell (kaish REPL with block output)
  # ==========================================================================

  # Creates ToolCall (ToolKind::Shell) and ToolResult (ToolKind::Shell) blocks, streams output via BlockEvents
  shellExecute @7 (code :Text, contextId :Data, trace :TraceContext, userInitiated :Bool) -> (outcome :ShellExecuteOutcome);

  # Shell state (kaish working directory and last result)
  getCwd @8 () -> (path :Text);

  setCwd @9 (path :Text) -> (success :Bool, error :Text);

  getLastResult @10 () -> (result :ShellExecResult);

  # Shell variable introspection (kaish scope)
  getShellVar @11 (name :Text) -> (value :ShellValue, found :Bool);

  setShellVar @12 (name :Text, value :ShellValue) -> (success :Bool, error :Text);

  listShellVars @13 () -> (vars :List(ShellVar));

  # Addressed forms of the durable context cwd operations. Unlike getCwd /
  # setCwd these never consult or mutate the connection's ambient joined
  # context, so one client can safely manage several sessions.
  getContextCwd @97 (contextId :Data, trace :TraceContext) -> (path :Text, found :Bool);

  setContextCwd @98 (contextId :Data, path :Text, trace :TraceContext) -> (success :Bool, error :Text);

  # ==========================================================================
  # VFS & mounts
  # ==========================================================================

  vfs @14 () -> (vfs :Vfs);

  listMounts @15 () -> (mounts :List(MountInfo));

  mount @16 (path :Text, source :Text, writable :Bool);

  unmount @17 (path :Text) -> (success :Bool);

  # ── VFS activity digest stream (Lane K, FSN slice-1, docs/scenes/vfs.md) ──
  # Push channel: server ticks a per-connection timer and streams
  # `onActivityDigest` callbacks reporting which directories have gotten hot
  # since this subscriber's last delivered digest. `intervalMs` is the
  # requested tick period; 0 requests the server default (1000ms), and the
  # server floors any request below 500ms. A quiet tick (nothing changed
  # anywhere since last delivery) sends nothing at all. Connection-scoped,
  # same lifecycle as subscribeEditor — no cross-connection dedupe, the
  # bridge simply dies with the connection.
  subscribeVfsActivity @89 (callback :VfsActivityEvents, intervalMs :UInt32);

  # ==========================================================================
  # Tool execution
  # ==========================================================================

  # Tool execution enters through shellExecute and retains an operation receipt.
  retired18 @18 ();

  getToolSchemas @19 (trace :TraceContext) -> (schemas :List(ToolSchema));

  # ==========================================================================
  # LLM operations & configuration (per-kernel multi-provider)
  # ==========================================================================

  prompt @20 (request :LlmRequest, trace :TraceContext) -> (promptId :Text);

  # A turn's model comes from its context's character instance binding alone
  # (`kj character slot set`, `kj context rotate`); there is no
  # default provider or model, and no per-context model assignment.
  retired21 @21 ();

  retired22 @22 ();

  retired23 @23 ();

  retired24 @24 ();

  # ==========================================================================
  # Context management & lifecycle (ContextId = 16-byte UUIDv7 as Data)
  # ==========================================================================

  listContexts @25 (trace :TraceContext) -> (contexts :List(ContextHandleInfo));

  # Creating a context is `kj context create`, run through `executeKj` from
  # the context that becomes its parent. There is no parentless create.
  retired26 @26 ();

  joinContext @27 (contextId :Data, instance :Text, trace :TraceContext) -> (contextId :Data);

  # Get this kernel's context ID and label
  getContextId @28 (trace :TraceContext) -> (id :Data, label :Text);

  # Rename a context's label
  renameContext @29 (contextId :Data, label :Text);

  # Set lifecycle state for a context (e.g., Staging → Live).
  setContextState @30 (contextId :Data, state :Text, trace :TraceContext) -> (success :Bool, error :Text);

  # Concluding a context is `kj context conclude`, run through `executeKj`:
  # the verb checks placement authority.
  retired31 @31 ();

  # Drop this session's binding to a context. Used by the constellation
  # archive flow so the drift router can mark the context Archived
  # without an active session re-resurrecting it on the next op.
  # Idempotent: returns true if the session held a binding to that
  # context, false otherwise.
  contextLeave @32 (contextId :Data, trace :TraceContext) -> (left :Bool);

  # List all presets for this kernel
  listPresets @33 (trace :TraceContext) -> (presets :List(PresetInfo));

  # ── Label resolution (DB-driven — deliberately NOT `listContexts`) ──

  # Resolve a label straight against KernelDb::find_context_by_label, bypassing
  # the in-memory DriftRouter entirely. `listContexts` reads the DriftRouter,
  # which `create_shared_kernel`'s boot-time recovery already re-registers
  # every NON-ARCHIVED context into on every restart (KernelDb is the
  # recovery source) — so for the common live/concluded case, `listContexts`
  # and this call agree. The gap is narrower than "never rehydrated": an
  # ARCHIVED context's DriftRouter entry does NOT survive a restart (recovery
  # filters `archived_at IS NULL`), so it stays durable (KernelDb row +
  # BlockStore document both survive) but invisible to listContexts until
  # something re-registers it (see joinContext's registry-heal). More to the
  # point for callers that must decide attach vs. suffix vs. create (the tui,
  # acp, cli and audio runtime): even WITHOUT any restart, a label a live
  # context already holds needs resolving here rather than through
  # listContexts, which would mean scanning + label-matching every context in
  # the kernel instead of one indexed lookup. `found = false` means no
  # context currently holds this label.
  resolveContextLabel @92 (label :Text, trace :TraceContext) -> (found :Bool, info :ContextHandleInfo);

  # Retired: a context's `originHost` is stamped at creation by `kj session
  # attach --host`; clients read it back through `ContextHandleInfo.originHost`.
  retired94 @94 ();

  # ── Time-well ring placement (docs/timewell.md) ──

  # Promotion, demotion, pause, resume, and archive are `kj context
  # promote|demote|pause|resume|archive`, run through `executeKj`: the verbs
  # check authority, latch each step that archives behind `--confirm`, and
  # run the archive rc lifecycle.
  retired83 @83 ();
  retired84 @84 ();
  retired85 @85 ();
  retired86 @86 ();

  # ── Per-client durable view state (docs/shared-state.md "Retiring KV") ──
  # The kernel-managed replacement for the app's one production KV use:
  # "reopen the context this window was last looking at" on reconnect. Backed
  # by a small normalized `client_views` KernelDb row keyed by the app's
  # stable per-installation client id — not a stringly KV namespace.

  # Record the last-viewed context for `clientId`. Idempotent re-write on the
  # same value is harmless (the app fires this on every context switch,
  # including the restore itself).
  setLastContext @80 (clientId :Text, contextId :Text);

  # Read back the last-viewed context for `clientId`. `found = false` when no
  # view is on record for this client (matches `kvGet`/`getShellVar`'s
  # value+found shape rather than an empty-string sentinel).
  getClientView @81 (clientId :Text) -> (contextId :Text, found :Bool);

  # ==========================================================================
  # Blocks: queries
  # ==========================================================================

  # Fetch blocks by query: all, byIds, or byFilter.
  #
  # `version` is the context's mutation counter **at the instant the blocks
  # were read** — both come from one guard, so no mutation can slip between
  # them. It is what joins a snapshot to the change feed: a client subscribes,
  # fetches here, then discards every buffered delivery at or below this
  # version and applies the rest (docs/change-feed.md rules 21-26). Without it
  # a client cannot tell whether a buffered append is already included, and
  # applying one twice corrupts the text.
  getBlocks @34 (contextId :Data, query :BlockQuery, trace :TraceContext) -> (blocks :List(BlockSnapshot), version :UInt64);

  # Projected revision of a context's block document, with no oplog bytes:
  # clients use it for staleness/gap detection without decoding DTE.
  getContextVersion @35 (contextId :Data, trace :TraceContext) -> (version :UInt64);

  # Whether a context has a turn executing right now. An agentic turn
  # alternates model block → tool_call(running) → tool_result(done) → model
  # block; between a tool result landing and the next model block appearing
  # is a live LLM round trip during which nothing is Running or Pending, so
  # block status alone cannot answer this (`Kernel::turn_in_flight`). A
  # frontend without access to the kernel's turn-liveness registry — ACP's
  # quiet-poll fallback, once per quiet window — asks here instead of
  # inferring liveness from block state.
  turnInFlight @102 (contextId :Data, trace :TraceContext) -> (inFlight :Bool);

  # Compact a context's oplog, bumping sync generation. Server-side
  # maintenance only (docs/change-feed.md "Deleted by this change") — a
  # client holding materialized block state (via `ContextObserver` /
  # `getBlocks`) is unaffected and is not notified.
  compactContext @36 (contextId :Data, trace :TraceContext) -> (newSize :UInt64, generation :UInt64);

  # ==========================================================================
  # Blocks: subscriptions
  # ==========================================================================

  subscribeBlocks @37 (callback :BlockEvents);

  # Subscribe to block events with server-side filtering.
  # Like subscribeBlocks but the server applies the filter before sending,
  # reducing bandwidth and client CPU during high-throughput streaming.
  subscribeBlocksFiltered @38 (callback :BlockEvents, filter :BlockEventFilter, instance :Text);

  # Subscribe to ONE context's change feed (docs/change-feed.md). The
  # replacement for the two methods above, and for the raw-operation events
  # they carry; they remain only until the in-repo clients migrate.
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
  subscribeContext @39 (contextId :Data, observer :ContextObserver, trace :TraceContext);

  # ==========================================================================
  # Blocks: mutation & curation
  # ==========================================================================

  # Set the excluded flag on a block (staging curation).
  setBlockExcluded @40 (contextId :Data, blockId :BlockId, excluded :Bool, trace :TraceContext) -> (ackVersion :UInt64);

  # Move a block to a new position. When `hasAfter` is true, `after` is
  # the block to land after; otherwise the block is parked at the
  # beginning of the document. Mirrors the `has_parent_id` idiom used
  # elsewhere in the schema.
  moveBlock @41 (contextId :Data, blockId :BlockId, hasAfter :Bool, after :BlockId, trace :TraceContext) -> (ackVersion :UInt64);

  # ==========================================================================
  # Blocks: timeline & lineage
  # ==========================================================================

  # The past is read-only, but forking is ubiquitous.

  # Cherry-pick a block into another context (carries lineage)
  cherryPickBlock @47 (sourceBlockId :BlockId, targetContextId :Data, trace :TraceContext) -> (newBlockId :BlockId);

  # Get context version history for timeline scrubber
  getContextHistory @48 (contextId :Data, limit :UInt32, trace :TraceContext) -> (snapshots :List(VersionSnapshot));

  # ── RPC authoring (docs/change-feed.md, "The feed is read-only, and that
  # is the whole client contract") ────────────────────────────────────────
  #
  # The verbs that let a client author blocks WITHOUT being a storage replica.
  # There is no client-facing RPC for editing block text; concurrent merge
  # into kernel documents is structurally impossible, not merely unused.
  #
  # Why not the existing `block_create` MCP tool: it hardcodes `after`,
  # `Status::Done` and `ContentType::Plain`, and its `metadata` argument is
  # parsed and then never read — so tool blocks routed through it arrive with
  # no name and no input, and NOTHING errors. That silent-drop is exactly
  # what these verbs exist to avoid, which is why every tool field below is
  # a first-class parameter.
  #
  # Shape follows Amy's ruling (2026-08-13): a tool call and its result take
  # "a quick lock at startup, then run independently … so the async result
  # can flow when it's ready." So authoring is a RESERVATION, not a
  # transaction. `authorBlock` is short and returns an id; the result arrives
  # later as its own `authorBlock` (parented to the call) plus a
  # `completeBlock` on the call. Concurrent tool calls share nothing but their
  # own ids, and a ToolCall sitting at `running` is a legitimate pending state
  # — the tool really is still running — not an orphan. Serialization, where a
  # tool needs it, is that tool's choice rather than a property baked in here.

  # Author one block. `principalId` is supplied by the caller: shared-trust
  # model, same as the self-reported origin host, and the
  # kernel-side `insert_block_as` this lands on already takes an explicit
  # principal. Callers pass their agent-session principal
  # (`PrincipalId::for_agent_session`) so a block names the agent that caused
  # it and keeps naming it across process restarts.
  #
  # Empty `Data`/`Text` means absent: no `parentId` = root, no `afterId` =
  # append, no `toolName`/`toolInput` = not a tool block. `contentType` is the
  # MIME hint (empty = heuristic detection), matching `BlockSnapshot`.
  authorBlock @95 (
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
  completeBlock @96 (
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

  # Interrupt a running LLM stream or shell jobs for a context.
  # immediate=false → soft interrupt (stop agentic loop after current tool turn).
  # immediate=true  → hard interrupt (abort LLM stream + kill all kaish jobs).
  # Returns success=false when context has no active interrupt state (i.e. nothing running).
  interruptContext @42 (contextId :Data, immediate :Bool, trace :TraceContext) -> (success :Bool);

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
  subscribeTurnEvents @91 (callback :TurnEvents);

  # ==========================================================================
  # Input document (compose draft per context)
  # ==========================================================================

  # Each context has a companion draft block for compose input — an ordinary
  # block at `Status::Draft`, one per (context, principal). Any participant
  # can read/write it. Submit snapshots it to a conversation block.

  # High-level edit: insert text at position, delete characters
  editInput @43 (contextId :Data, pos :UInt64, insert :Text, delete :UInt64, trace :TraceContext) -> (outcome :EditInputOutcome);

  # Full state fetch for join/reconnect recovery
  getInputState @44 (contextId :Data, trace :TraceContext) -> (content :Text, ops :Data, version :UInt64);

  # Atomic submit: read input, create block, clear input.
  # Mode is explicit — no prefix detection. `edge` is a null pointer (check
  # with the generated has_edge()) when the client sends none; the kernel
  # never guesses one.
  submitInput @45 (contextId :Data, mode :InputMode, trace :TraceContext, edge :InputEdge) -> (outcome :SubmitInputOutcome);

  # Clear the input document for a context (discard draft).
  # Emits InputCleared so all clients can reset their compose state.
  clearInput @46 (contextId :Data, trace :TraceContext) -> ();

  # ==========================================================================
  # Semantic search & clustering
  # ==========================================================================

  # Semantic search: find contexts similar to a text query
  searchSimilar @49 (query :Text, k :UInt32, trace :TraceContext) -> (results :List(SimilarContext));

  # Context neighbors: find contexts similar to a given context
  getNeighbors @50 (contextId :Data, k :UInt32, trace :TraceContext) -> (results :List(SimilarContext));

  # Clustering: group contexts by semantic similarity
  getClusters @51 (minClusterSize :UInt32, trace :TraceContext) -> (clusters :List(ContextCluster));

  # ==========================================================================
  # Drift (cross-context communication with provenance)
  # ==========================================================================

  # List staged drifts pending flush
  driftQueue @52 () -> (staged :List(StagedDriftInfo));

  # Cancel a staged drift by ID
  driftCancel @53 (stagedId :UInt64) -> (success :Bool);

  # Inspect the drift router's dead-letter queue. Non-consuming — pairs with
  # replayDeadLetter. Drifts land here when MAX_DRIFT_RETRIES is exceeded or
  # the target context unregisters before delivery.
  listDeadLetters @54 (trace :TraceContext) -> (items :List(DeadLetter));

  # Replay a dead-letter item by id: extract from DLQ, reset retry count,
  # push back to the staging queue for another flush attempt. Returns
  # `replayed = false` when the id isn't present (already drained or
  # never queued).
  replayDeadLetter @55 (id :UInt64, trace :TraceContext) -> (replayed :Bool);

  # ==========================================================================
  # Configuration
  # ==========================================================================

  # Config files (theme.toml, bindings.toml, mcp.toml, etc.) are ordinary host
  # files under /config, reached through the VFS. This RPC exists for a client
  # that has no `kj` context yet — bootstrap, before whoami — everything else
  # reads config the way it reads any other file.

  # Get config content
  getConfig @56 (path :Text) -> (content :Text, error :Text);

  # ==========================================================================
  # MCP (Model Context Protocol) management
  # ==========================================================================

  listMcpServers @57 () -> (servers :List(McpServerInfo));

  retired58 @58 ();

  # MCP Resources (push-first with caching)
  listMcpResources @59 (server :Text, trace :TraceContext) -> (resources :List(McpResource));

  subscribeMcpResources @60 (callback :ResourceEvents, instance :Text);

  # MCP Roots (client advertises workspaces to servers)
  setMcpRoots @61 (roots :List(McpRoot));

  # MCP Prompts (poll-based with optional caching)
  listMcpPrompts @62 (server :Text) -> (prompts :List(McpPrompt));

  getMcpPrompt @63 (server :Text, name :Text, arguments :Text) -> (messages :List(McpPromptMessage));

  # MCP Progress (push-based streaming)
  subscribeMcpProgress @64 (callback :ProgressEvents);

  # MCP Elicitation (server-initiated requests for user input)
  subscribeMcpElicitations @65 (callback :ElicitationEvents, instance :Text);

  # MCP Completion (request/response)
  completeMcp @66 (server :Text, refType :Text, refName :Text, argName :Text, value :Text) -> (result :McpCompletionResult);

  # MCP Logging
  setMcpLogLevel @67 (server :Text, level :Text);

  subscribeMcpLogs @68 (callback :LoggingEvents);

  # MCP Cancellation
  cancelMcpRequest @69 (server :Text, requestId :Text);

  # ==========================================================================
  # Peer roster
  # ==========================================================================

  # Peers are named roster entries (the Bevy app, TUI, MCP servers). A nick
  # belongs to the principal holding it: an attach under a held nick by a
  # different principal is refused, and only the owner detaches it. The same
  # principal re-attaching replaces its own entry. Nicks starting `audio/` are
  # reserved for `attachAudioNode`. `commands` is accepted for wire
  # compatibility and never called.

  # Attach a peer to this kernel's roster.
  attachPeer @70 (config :PeerConfig, commands :PeerCommands) -> (info :PeerInfo);

  # List all attached peers on this kernel.
  listPeers @71 () -> (peers :List(PeerInfo));

  # Detach every peer the caller holds under `nick`. Refused when another
  # principal holds it, and for `audio/` nicks (an audio node leaves when its
  # daemon disconnects).
  detachPeer @72 (nick :Text);

  # Retired: the kernel no longer invokes peers. Editor pop-ups ride
  # `EditorEvents.onEditorOpen`; the audio daemon uses `attachAudioNode`.
  retired73 @73 ();

  # ==========================================================================
  # In-app editor sessions (the vi/edit builtin; see docs/vi.md)
  # ==========================================================================

  # A kernel-owned vi session bound to the block that owns a path's text.
  # Session ids are global (no contextId needed); the path resolves the owner.
  # Renderers draw `editorState`/`subscribeEditor` and forward keys to
  # `editorKeys`. Edits mirror onto the block — rc/config permission errors
  # surface here loudly (crash over corruption).

  editorOpen @74 (path :Text, trace :TraceContext) -> (state :EditorState);
  # `yank` is set when the batch yanked (`y`, never a delete) and unset
  # otherwise; check with `hasYank`. Only the caller that sent the keys gets it.
  editorKeys @75 (sessionId :UInt64, keys :Text, trace :TraceContext) -> (state :EditorState, yank :EditorYank);
  editorState @76 (sessionId :UInt64, trace :TraceContext) -> (state :EditorState);
  editorSave @77 (sessionId :UInt64, trace :TraceContext) -> (state :EditorState);
  editorQuit @78 (sessionId :UInt64, trace :TraceContext) -> ();

  # Push channel: server streams editor state changes (incl. future remote merges).
  subscribeEditor @79 (callback :EditorEvents);

  # Insert `text` at the session's cursor — a paste, not keystrokes:
  # `editorKeys`' notation cannot carry a literal `<`. Lands wherever the
  # cursor already is and leaves the session's mode untouched (insert stays
  # insert, normal stays normal); refuses with the state unchanged while the
  # `:` command line is open, reporting on `EditorState.message`.
  editorInsert @105 (sessionId :UInt64, text :Text, trace :TraceContext) -> (state :EditorState);

  # Apply the register writes a key made in this client's editor, in order,
  # to the caller's registers on the kernel. The kernel writes them to its
  # table, then sends each to the caller's other connections through
  # `EditorEvents.onRegisterWrite`. A write naming a register outside a-z,
  # or a failed table write, refuses them all.
  registersPut @111 (writes :List(RegisterWrite), trace :TraceContext) -> ();
  # The caller's text registers as the kernel holds them; an empty register
  # is left out.
  registersGet @112 (trace :TraceContext) -> (cells :List(RegisterCell));

  # ==========================================================================
  # Transport and time (tracks, MIDI capture/presence, clock estimates)
  # ==========================================================================

  # ── Tracks (docs/tracks.md; the time well's Stage 3 wire slice) ──

  # Enumerate every track's live state, straight from the beat scheduler's
  # in-memory TrackState (see TrackInfo). Empty when no tracks exist or no
  # scheduler is wired (embedded/test kernels).
  listTracks @82 (trace :TraceContext) -> (tracks :List(TrackInfo));

  # Commit a captured-MIDI batch onto the track `contextId` is attached to
  # (docs/midi.md M2, "the ear is the sink's twin" — the structural reverse
  # of RenderCue: the app hears, collates on its musical timer, and pushes;
  # the kernel quantizes to the track grid and lands one data-only block in
  # the score context). `mime` must be the MIDI_CAPTURE_MIME batch record.
  # `casHash` "" = `payload` carries the record inline (the only form built
  # today; a non-empty casHash is the reserved CAS arm, mirroring
  # RenderCue's union — rejected until the client→kernel CAS write surface
  # lands, docs/issues.md).
  commitCapture @87 (contextId :Data, mime :Text, payload :Data, casHash :Text, trace :TraceContext) -> (outcome :CommitCaptureOutcome);

  # One clock reference from an edge observer (docs/midi.md M3, "distribute
  # tempo, not pulses" — the reverse of the BeatSync push, third mirror in
  # the set): the observed master's beat coordinate + tempo, stamped with
  # the observer's wallclock. ~2 Hz fire-and-forget; the kernel resolves the
  # sender's track and slaves it only when that track's clock is `modeled`
  # (`kj transport clock <track> modeled`). `source` is the observed ALSA
  # port ("client:port"), for logs/attribution.
  reportClockEstimate @88 (contextId :Data, beat :Float64, tempoBps :Float64, epochNs :UInt64, source :Text, trace :TraceContext) -> ();

  # ── Sink-fed MIDI presence (docs/midi-next.md "Presence is sink-fed") ──

  # The app matches, the kernel records. A sink watches platform hotplug,
  # matches port facts against the backend-neutral match strings in
  # /etc/midi/devices/<name>, and reports here; the kernel writes the report
  # into its EPHEMERAL /run/midi/<device> store as provenance-tagged facts
  # (source: "sink"). Not context-scoped: presence is a fact about the rig,
  # not about a conversation. `present` false is a first-class report (unplug)
  # — stale presence that lies is worse than none, so the sink says so rather
  # than going quiet. `backend` is the reporting sink's platform backend
  # ("alsa", "coremidi"); `epochNs` is its wallclock at observation, and a
  # report older than the one on file is dropped (latest timestamp wins).
  # No facade gate, on purpose (the reportClockEstimate stance): presence is
  # inert sensor data, and every player is inside the trust boundary.
  # `sinkHost` is the reporting sink's own name for its machine — display and
  # provenance only, so `kj midi list` can answer "live, but WHERE?" across a
  # rig. It is NEVER the key anything is reaped by: presence is bound to the
  # *connection* the report arrived on (the kernel attaches its own
  # per-connection id and drops every record attributed to a connection when
  # it dies), because a sink that crashes cannot send an unplug and cannot be
  # trusted to identify itself honestly either. Empty from an older peer.
  reportMidiPresence @90 (device :Text, present :Bool, backend :Text, ports :List(MidiPortFact), epochNs :UInt64, trace :TraceContext, sinkHost :Text) -> ();

  # Retired: HookAction::Ask now runs through the approval ledger
  # (docs/gate-resume.md) and announces via subscribeLedgerEvents.
  retired93 @93 ();

  # Kernel-wide: a ledger change can originate from any call path, so one
  # subscription serves every context. Pushes every ask changed after
  # `sinceGeneration`; pass the generation a `listAsks` returned. Delivery
  # coalesces within the change feed's latency budget
  # (`kaijutsu-server`'s `context_feed::FEED_BATCH_WINDOW`).
  subscribeLedgerEvents @101 (callback :LedgerEvents, sinceGeneration :Int64);

  # ==========================================================================
  # kj (context-addressed command execution)
  # ==========================================================================

  # Run one context-addressed kj invocation through the materialized kaish
  # builtin. argv excludes the leading "kj". Keeping argv structured prevents
  # command text from becoming an unintended general shell surface. The latch
  # fields reserve the confirmation round trip even though the first ACP
  # catalog is deliberately read-mostly.
  #
  # quiet: run the verb but author no blocks for it. For a client's own
  # bookkeeping, never for a player's command.
  executeKj @99 (contextId :Data, argv :List(Text), trace :TraceContext, quiet :Bool) -> (outcome :ExecuteKjOutcome);

  # ACP-facing command metadata. argvPrefix is the exact kj argv represented
  # by name; clients append parsed user arguments. The server owns curation so
  # every frontend observes the same loadout-aware surface.
  getKjCommandCatalog @100 (contextId :Data, trace :TraceContext) -> (commands :List(KjCommand));

  # Retired: dry-run hook evaluation for players outside the kernel.
  retired103 @103 ();

  # ── Sink-fed audio inventory (docs/audio-daemon.md "One inventory owner") ──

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
  reportAudioInventory @104 (node :Text, revision :UInt64, observedEpochNs :UInt64, report :Data) -> ();

  # ── Client-declared MCP servers (docs/acp.md, "Client-declared MCP servers") ──

  # Replace this connection's MCP servers for one context with `servers`;
  # an empty list withdraws them. The kernel starts each new or changed
  # server, grants it to that context alone (`*` never covers it), and
  # stops it when no connection declares it any more — including when the
  # declaring connection closes. Redeclaring an unchanged server keeps its
  # running process. Returns each server's broker instance id, in order.
  #
  # On failure nothing changes and `error` names the server. `invalid` is
  # true when the declaration itself must change (a duplicate name, an
  # empty name or command, a name an mcp.toml server already holds) and
  # false when a server failed to start.
  declareContextMcpServers @106 (contextId :Data, servers :List(ContextMcpServer), trace :TraceContext)
      -> (instances :List(Text), error :Text, invalid :Bool);

  # ── The approval ledger (docs/approval-identity.md) ─────────────────────
  # No context: the ledger is kernel-wide, and the caller is the
  # connection's principal.

  # Asks matching `filter`, the ledger generation they were read at, and
  # how many matched before `limit`.
  listAsks @107 (filter :AskFilter, trace :TraceContext)
      -> (generation :Int64, asks :List(AskSummary), total :UInt64);

  # One ask's full record. `ask` is absent when no such ask exists.
  getAsk @108 (requestId :Text, trace :TraceContext) -> (ask :AskDetail);

  # Answer an ask as its assigned reviewer. Recorded in the ledger only;
  # no block is authored. `remember` absent: no standing rule.
  decideAsk @109 (requestId :Text, verdict :AskVerdict, remember :Remember, trace :TraceContext)
      -> (outcome :AskAnswerOutcome);

  # Reassign a pending ask. The assigned reviewer or the lineage root of the
  # ask's context may. An empty `to` names the next responsible character
  # above the current reviewer.
  escalateAsk @110 (requestId :Text, to :Data, trace :TraceContext)
      -> (outcome :AskAnswerOutcome);

  # ── Kernel-hosted kaish REPL sessions (Ctrl+Z) ──────────────────────────
  # Attach to (or create) the persistent kaish REPL associated with `contextId`.
  replAttach @113 (contextId :Data, clientLabel :Text, trace :TraceContext)
      -> (snapshot :ReplSnapshot);

  # Execute one kaish statement in a REPL session.
  replExec @114 (replId :UInt64, code :Text, trace :TraceContext)
      -> (reply :ReplExecReply);

  # Cancel any running foreground command in a REPL session without closing it.
  replInterrupt @115 (replId :UInt64, trace :TraceContext) -> (interrupted :Bool);

  # Replace a REPL session with a fresh shell while keeping its context binding.
  replReset @116 (replId :UInt64, trace :TraceContext) -> (snapshot :ReplSnapshot);

  # ── Audio node daemons ──────────────────────────────────────────────────

  # Register an audio daemon so `kj audio` verbs can reach it. `node` is
  # `audio/<host>` and must equal the name of the character the connection
  # authenticated as: the daemon's SSH identity IS its node. The kernel calls
  # `commands` only from its own audio verbs. `instance` is a unique-per-process
  # token; the same principal re-attaching an instance replaces its entry, a
  # new instance of the same node replaces the older ones (a restarted daemon
  # whose old connection is half open), and a stale connection's teardown
  # never removes the newer attach.
  attachAudioNode @117 (node :Text, instance :Text, commands :AudioNodeCommands)
      -> (info :PeerInfo);

  # ── Console assist ──────────────────────────────────────────────────────
  # The owner's own calls for their console assist. Each refuses unless the
  # connection's key has role `user` in auth.db now and the caller owns the
  # console; see the console assist header above.

  consoleAssistStatus @118 (consoleCtx :Data, trace :TraceContext)
      -> (state :ConsoleAssistState);

  consoleAssistSubmit @119 (consoleCtx :Data, text :Text, trace :TraceContext)
      -> (result :ConsoleAssistSubmitResult);

  consoleAssistDecide @120 (askId :Text, allow :Bool, trace :TraceContext)
      -> (result :ConsoleAssistDecideResult);

  consoleAssistStop @121 (consoleCtx :Data, trace :TraceContext)
      -> (result :ConsoleAssistStopResult);

  # ── Kernel Skills ───────────────────────────────────────────────────────
  # Markdown guides mounted at `/config/skills/<slug>/SKILL.md`. A skill is
  # data, never a tool. Both calls require the connection's authenticated
  # principal to hold authority over its joined active context; the catalog
  # is closed and never accepts filesystem paths.

  # Discoverable skill metadata, sorted by name. Content stays out until
  # `readSkill`; returns an error when the connection has no authorized active
  # context or the catalog cannot be read.
  listSkills @122 (trace :TraceContext) -> (skills :List(SkillMetadata));

  # One skill's Markdown, at most 64 KiB. `nameOrUri` must be an exact slug
  # from `listSkills` or its canonical `kj://skills/<slug>/SKILL.md`; any other
  # string is refused.
  readSkill @123 (nameOrUri :Text, trace :TraceContext) -> (content :Text);
}
