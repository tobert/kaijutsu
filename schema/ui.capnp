@0xb2bb36d0c3099387;

using Common = import "/common.capnp";

# Kaijutsu UI RPC Schema (Protocol v2)
# Standalone Cap'n Proto interface carried exclusively on the `kaijutsu-ui`
# SSH subsystem. Admits authenticated user, agent, device, and unknown keys,
# bounded by `Reader::may_read` and `RpcGate` admission tiers (T0-T3).
# Console administration (`kaijutsu-console`), approval ledger and `mcp-<owner>`
# session binding (`kaijutsu-control`), audio/MIDI rigs (`kaijutsu-audio`),
# video rigs (`kaijutsu-video`), and headset scene control (`kaijutsu-xr`)
# live in separate standalone schemas.

# ============================================================================
# Core identity and primitives
# ============================================================================
# Distributed tracing, who is talking, and the block address every other type is keyed by.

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
  blockId @0 :Common.BlockId;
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
  id @0 :Common.BlockId;

  # DAG structure
  parentId @1 :Common.BlockId;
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
  toolCallId @17 :Common.BlockId;       # Reference to parent toolCall block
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
  edgeBlockId @46 :Common.BlockId;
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
    byIds @1 :List(Common.BlockId);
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
  parentId @8 :Common.BlockId;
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
  textReplaced @11;
  # style_spans/provenance changed after insert — reprojection
  # (`kj block reproject`) or a late-arriving ingest projection.
  spansChanged @12;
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

# `VfsErrorKind` lives in `common.capnp` so `ui.capnp` and `audio.capnp` share one wire enum.

# ── Refusable results ────────────────────────────────────────────────────
# The methods a gate or a capability can refuse. Each returns one of
# these instead of a bare value, so a refusal cannot be missed by a caller
# that forgot to check a flag: the union makes the match exhaustive.

struct ShellExecuteOutcome {
  union {
    ok @0 :Common.BlockId;         # commandBlockId
    refused @1 :Common.Refusal;
  }
  operationId @2 :Text;     # durable handle, including when waiting for approval
  commandBlockId @3 :Common.BlockId;
}

struct EditInputOutcome {
  union {
    ok @0 :UInt64;          # ackVersion
    refused @1 :Common.Refusal;
  }
}

struct SubmitInputOutcome {
  union {
    ok @0 :Common.BlockId;         # commandBlockId
    refused @1 :Common.Refusal;
  }
}

struct ExecuteKjOutcome {
  union {
    ok :group {
      exitCode @0 :Int32;
      stdout @1 :Text;
      stderr @2 :Text;
      commandBlockId @3 :Common.BlockId;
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
    refused @9 :Common.Refusal;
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
  parentResourceBlockId @11 :Common.BlockId;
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
  blockId @0 :Common.BlockId;
  suffix @1 :Text;
}

# A block's text changed in a way that was not an append. Carries the whole
# after-text: an insert in the middle, a delete, and a splice are all this.
# NEVER compare character counts to decide whether anything changed: a replace
# can keep the count.
struct TextReplace {
  blockId @0 :Common.BlockId;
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
  afterId @1 :Common.BlockId;
  hasAfterId @2 :Bool;
}

# A block's styled spans (and/or provenance tag) changed after insert —
# reprojection or a late-arriving ingest projection. Snapshot-only fields:
# never on BlockHeader, never in metadataChanged (that struct is scalar-only
# by charter).
struct BlockSpansChange {
  blockId @0 :Common.BlockId;
  styleSpans @1 :List(StyleSpan);
  provenanceTransform @2 :Text;   # "" = no provenance tag
  provenanceVersion @3 :UInt32;
}

# A block moved. `hasAfterId` false means "to the beginning".
struct BlockMove {
  blockId @0 :Common.BlockId;
  afterId @1 :Common.BlockId;
  hasAfterId @2 :Bool;
}

struct BlockStatusChange {
  blockId @0 :Common.BlockId;
  status @1 :Status;
}

# One boolean flag flipped. Which flag is carried by the `ContextEvent` union
# arm (`collapsedChanged` / `excludedChanged`), not by a field here, so an
# unhandled arm is a compile error rather than a silently ignored flag name.
struct BlockFlagChange {
  blockId @0 :Common.BlockId;
  value @1 :Bool;
}

struct BlockMetadataChange {
  blockId @0 :Common.BlockId;
  metadata @1 :BlockMetadata;
}

struct BlockOutputChange {
  blockId @0 :Common.BlockId;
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
    blockDeleted @2 :Common.BlockId;
    blockMoved @3 :BlockMove;
    textReplaced @4 :TextReplace;
    statusChanged @5 :BlockStatusChange;
    collapsedChanged @6 :BlockFlagChange;
    excludedChanged @7 :BlockFlagChange;
    metadataChanged @8 :BlockMetadataChange;
    outputChanged @9 :BlockOutputChange;
    spansChanged @10 :BlockSpansChange;
  }
}

# One block cursor in a `Kernel.readText` poll.
struct TextReadRequest {
  blockId @0 :Common.BlockId;
  # Opaque generation token returned by the previous readText for this block.
  # Pass 0 on first read (or after a replacement) to read from offset 0.
  gen @1 :UInt64;
  # Unicode scalar (`char`) offset the caller already holds for `gen`.
  # Ignored when `gen` differs from the server's current generation.
  have @2 :UInt64;
}

# One block's text delta or full replacement returned by `Kernel.readText`.
struct TextReadSlice {
  blockId @0 :Common.BlockId;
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
  # Next free ordinal: 12. Rig-only MIDI `exchange` lives on `audio.capnp`;
  # `onRenderCue` / `onBeatSync` stay here as read-only passive timing output
  # gated on `may_read` without enrolling callers in `MidiExchangeRegistry`.

  onBlockInserted @0 (contextId :Data, block :BlockSnapshot, afterId :Common.BlockId, hasAfterId :Bool, subSeq :UInt64);
  onBlockDeleted @1 (contextId :Data, blockId :Common.BlockId, subSeq :UInt64);
  onBlockCollapsed @2 (contextId :Data, blockId :Common.BlockId, collapsed :Bool, subSeq :UInt64);
  onBlockMoved @3 (contextId :Data, blockId :Common.BlockId, afterId :Common.BlockId, hasAfterId :Bool, subSeq :UInt64);
  onBlockStatusChanged @4 (contextId :Data, blockId :Common.BlockId, status :Status, subSeq :UInt64);

  # Session control events (server → client)
  onContextSwitched @5 (contextId :Data, subSeq :UInt64);

  # Block excluded flag changed (staging curation)
  onBlockExcludedChanged @6 (contextId :Data, blockId :Common.BlockId, excluded :Bool, subSeq :UInt64);

  # Scalar metadata changed (exit code, stderr, content type, …).
  onBlockMetadataChanged @7 (contextId :Data, blockId :Common.BlockId, metadata :BlockMetadata, subSeq :UInt64);

  # Structured output changed independently of block text. An absent output
  # pointer clears it; a present empty value remains structured output.
  onBlockOutputChanged @8 (contextId :Data, blockId :Common.BlockId, output :OutputData, subSeq :UInt64);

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
  onSubscriptionTerminated @9 (reason :SubscriptionEndReason, topic :Text,
                                delivered :UInt64, capacity :UInt64);

  # Passive read-only musical-time lane (gated on `may_read`; does NOT enroll
  # callers in `MidiExchangeRegistry` or grant rig authority).
  onRenderCue @10 (contextId :Data, cue :Common.RenderCue, subSeq :UInt64);
  onBeatSync @11 (contextId :Data, beatRef :Common.BeatRef, subSeq :UInt64);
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
                      outputBlockId :Common.BlockId, hasOutputBlock :Bool,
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
      -> (data :Data, error :Common.VfsErrorKind);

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
# The UI kernel interface
# ============================================================================

interface UiWorld {
  # Next free ordinal: 2.
  whoami @0 () -> (identity :Common.Identity);

  # Exact UI_WIRE_VERSION match required; mismatch returns both versions.
  bindUi @1 (trace :Common.TraceContext, wireVersion :UInt32)
      -> (kernel :UiKernel, kernelId :Data, wireVersion :UInt32);
}

interface UiKernel {
  # Next free ordinal: 48.
  # Privileged console operations (`repl*`, `declareContextMcpServers`,
  # `assist*`, root-only `kj`) live on `console.capnp`.
  # Approval ledger operations and `mcp-<owner>` session binding live on
  # `control.capnp`.
  # Audio/MIDI rig operations live on `audio.capnp`.

  # Liveness & clock sample
  ping @0 (trace :Common.TraceContext) -> (kernelId :Data, serverTimeMs :UInt64, serverTimeNs :UInt64);

  # Shell (T2 FacadeReq::Shell) & durable context cwd
  shellExecute @1 (code :Text, contextId :Data, trace :Common.TraceContext, userInitiated :Bool, causalJson :Text) -> (outcome :ShellExecuteOutcome);
  getContextCwd @2 (contextId :Data, trace :Common.TraceContext) -> (path :Text, found :Bool);
  setContextCwd @3 (contextId :Data, path :Text, trace :Common.TraceContext) -> (success :Bool, error :Text);

  # VFS capability
  vfs @4 () -> (vfs :Vfs);

  # Tool schemas
  getToolSchemas @5 (trace :Common.TraceContext) -> (schemas :List(ToolSchema));

  # LLM prompt submission (T3 FacadeReq::SubmitInput)
  prompt @6 (request :LlmRequest, trace :Common.TraceContext) -> (promptId :Text);

  # Context roster, join, label lookup, principal-scoped window view
  listContexts @7 (trace :Common.TraceContext) -> (contexts :List(ContextHandleInfo));
  joinContext @8 (contextId :Data, instance :Text, trace :Common.TraceContext) -> (contextId :Data);
  getContextId @9 (trace :Common.TraceContext) -> (id :Data, label :Text);
  resolveContextLabel @10 (label :Text, trace :Common.TraceContext) -> (found :Bool, info :ContextHandleInfo);
  setLastContext @11 (clientId :Text, contextId :Text);
  getClientView @12 (clientId :Text) -> (contextId :Text, found :Bool);

  # Block queries & turn indicator
  getBlocks @13 (contextId :Data, query :BlockQuery, trace :Common.TraceContext) -> (blocks :List(BlockSnapshot), version :UInt64);
  getContextVersion @14 (contextId :Data, trace :Common.TraceContext) -> (version :UInt64);
  turnInFlight @15 (contextId :Data, trace :Common.TraceContext) -> (inFlight :Bool);

  # Block & context subscriptions
  subscribeBlocksFiltered @16 (callback :BlockEvents, filter :BlockEventFilter, instance :Text);
  subscribeContext @17 (contextId :Data, observer :ContextObserver, trace :Common.TraceContext);

  # Block curation & authoring
  setBlockExcluded @18 (contextId :Data, blockId :Common.BlockId, excluded :Bool, trace :Common.TraceContext) -> (ackVersion :UInt64);
  moveBlock @19 (contextId :Data, blockId :Common.BlockId, hasAfter :Bool, after :Common.BlockId, trace :Common.TraceContext) -> (ackVersion :UInt64);
  authorBlock @20 (
    contextId :Data,
    principalId :Data,
    role :Role,
    kind :BlockKind,
    status :Status,
    content :Text,
    contentType :Text,
    parentId :Common.BlockId,
    hasParentId :Bool,
    afterId :Common.BlockId,
    hasAfterId :Bool,
    toolName :Text,
    toolInput :Text,
    toolKind :ToolKind,
    hasToolKind :Bool,
    trace :Common.TraceContext
  ) -> (blockId :Common.BlockId, error :Text);
  completeBlock @21 (
    contextId :Data,
    blockId :Common.BlockId,
    status :Status,
    isError :Bool,
    exitCode :Int32,
    hasExitCode :Bool,
    trace :Common.TraceContext
  ) -> (success :Bool, error :Text);

  # Turn control & push feed
  interruptContext @22 (contextId :Data, immediate :Bool, trace :Common.TraceContext) -> (success :Bool);
  subscribeTurnEvents @23 (callback :TurnEvents);

  # Compose draft input
  editInput @24 (contextId :Data, pos :UInt64, insert :Text, delete :UInt64, trace :Common.TraceContext) -> (outcome :EditInputOutcome);
  getInputState @25 (contextId :Data, trace :Common.TraceContext) -> (content :Text, version :UInt64);
  submitInput @26 (contextId :Data, mode :InputMode, trace :Common.TraceContext, edge :InputEdge) -> (outcome :SubmitInputOutcome);

  # Staged drifts (per-row authorized)
  driftQueue @27 () -> (staged :List(StagedDriftInfo));
  driftCancel @28 (stagedId :UInt64) -> (success :Bool);

  # Bootstrap config read
  getConfig @29 (path :Text) -> (content :Text, error :Text);

  # Peer presence (non-audio; audio/* belongs to `kaijutsu-audio`)
  attachPeer @30 (config :PeerConfig) -> (info :Common.PeerInfo);
  listPeers @31 () -> (peers :List(Common.PeerInfo));
  detachPeer @32 (nick :Text);

  # In-app vi editor sessions & principal-scoped registers
  editorOpen @33 (path :Text, trace :Common.TraceContext) -> (state :EditorState);
  editorKeys @34 (sessionId :UInt64, keys :Text, trace :Common.TraceContext) -> (state :EditorState, yank :EditorYank);
  editorState @35 (sessionId :UInt64, trace :Common.TraceContext) -> (state :EditorState);
  editorSave @36 (sessionId :UInt64, trace :Common.TraceContext) -> (state :EditorState);
  editorQuit @37 (sessionId :UInt64, trace :Common.TraceContext) -> ();
  subscribeEditor @38 (callback :EditorEvents);
  editorInsert @39 (sessionId :UInt64, text :Text, trace :Common.TraceContext) -> (state :EditorState);
  registersPut @40 (writes :List(RegisterWrite), trace :Common.TraceContext) -> ();
  registersGet @41 (trace :Common.TraceContext) -> (cells :List(RegisterCell));

  # Read-only track state for UI transport display
  listTracks @42 (trace :Common.TraceContext) -> (tracks :List(Common.TrackInfo));

  # Scoped `kj` execution (refuses root-only `kj.person`/admin verbs; those
  # require `kaijutsu-console`) and loadout-aware command catalog
  executeKj @43 (contextId :Data, argv :List(Text), trace :Common.TraceContext, quiet :Bool) -> (outcome :ExecuteKjOutcome);
  getKjCommandCatalog @44 (contextId :Data, trace :Common.TraceContext) -> (commands :List(KjCommand));

  # Kernel skills catalog
  listSkills @45 (trace :Common.TraceContext) -> (skills :List(SkillMetadata));
  readSkill @46 (nameOrUri :Text, trace :Common.TraceContext) -> (content :Text);

  # Pull-based streaming block text
  readText @47 (contextId :Data, requests :List(TextReadRequest), waitMs :UInt64, trace :Common.TraceContext)
      -> (slices :List(TextReadSlice), nextPollMs :UInt64);
}
