@0x9217081d9c0ddedf;

using Common = import "/common.capnp";

# Kaijutsu Console RPC Schema (Protocol v2)
# Standalone Cap'n Proto interface carried exclusively on the `kaijutsu-console`
# SSH subsystem. Handshake-gated strictly to verified live `KeyRole::User`
# keys belonging to a live root person (`characters.root = true`, not retired).

# ── Root-console kj execution ──────────────────────────────────────────────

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
      data @8 :Text;
      hasCommandBlockId @10 :Bool;
    }
    refused @9 :Common.Refusal;
  }
}

# ── Host-side stdio MCP server declaration (Ring 0, OwnerUserKey only) ─────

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

# ── Kernel-hosted kaish REPL sessions (Ctrl+Z) ─────────────────────────────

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

# Typed outcome for `replExec`: returns a structured `Common.Refusal` when
# policy, facade, or gate admission stops execution instead of throwing a raw
# RPC error.
struct ReplExecOutcome {
  union {
    ok @0 :ReplExecReply;
    refused @1 :Common.Refusal;
  }
}

# ── Console assist (root person private assist) ────────────────────────────

enum ConsoleAssistRefusal {
  notUserKey @0;
  notOwner @1;
  notConfigured @2;
  noModel @3;
  busy @4;
  stale @5;
  stopped @6;
  alreadyDecided @7;
  notAProposal @8;
  digestMismatch @9;
}

enum ConsoleProposalOutcome {
  done @0;
  failed @1;
  unknown @2;
  denied @3;
}

struct CreateCollaborator {
  label @0 :Text;
  template @1 :Text;
}

struct ConsoleProposal {
  askId @0 :Text;
  epoch @1 :UInt64;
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
    unavailable @0 :ConsoleAssistRefusal;
    idle @1 :Text;
    responding @2 :ConsoleAssistResponding;
    awaitingDecision @3 :ConsoleProposal;
    result @4 :ConsoleProposalResult;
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

# ── Handshake & Console capability ─────────────────────────────────────────

interface ConsoleWorld {
  whoami @0 () -> (identity :Common.Identity);

  # Exact CONSOLE_WIRE_VERSION match required; mismatch returns both versions.
  bindConsole @1 (trace :Common.TraceContext, wireVersion :UInt32)
      -> (console :Console, kernelId :Data, wireVersion :UInt32);
}

interface Console {
  # Next free ordinal: 11.

  ping @0 (trace :Common.TraceContext)
      -> (kernelId :Data, serverTimeMs :UInt64, serverTimeNs :UInt64);

  # Root-person `kj` execution (includes `kj.person` asks, quiesce/status,
  # and privileged administration verbs unavailable on `kaijutsu-ui`).
  executeKj @1 (contextId :Data, argv :List(Text), trace :Common.TraceContext, quiet :Bool)
      -> (outcome :ExecuteKjOutcome);

  # Replace this connection's host-side stdio MCP servers for `contextId`.
  declareContextMcpServers @2 (contextId :Data, servers :List(ContextMcpServer), trace :Common.TraceContext)
      -> (instances :List(Text), error :Text, invalid :Bool);

  # Kernel-hosted kaish REPL sessions (Ctrl+Z).
  replAttach @3 (contextId :Data, clientLabel :Text, trace :Common.TraceContext)
      -> (snapshot :ReplSnapshot);
  replExec @4 (replId :UInt64, code :Text, trace :Common.TraceContext)
      -> (outcome :ReplExecOutcome);
  replInterrupt @5 (replId :UInt64, trace :Common.TraceContext)
      -> (interrupted :Bool);
  replReset @6 (replId :UInt64, trace :Common.TraceContext)
      -> (snapshot :ReplSnapshot);

  # Private console assist (re-verifies live KeyRole::User in auth.db per call).
  assistStatus @7 (consoleCtx :Data, trace :Common.TraceContext)
      -> (state :ConsoleAssistState);
  assistSubmit @8 (consoleCtx :Data, text :Text, trace :Common.TraceContext)
      -> (result :ConsoleAssistSubmitResult);
  assistDecide @9 (askId :Text, allow :Bool, trace :Common.TraceContext)
      -> (result :ConsoleAssistDecideResult);
  assistStop @10 (consoleCtx :Data, trace :Common.TraceContext)
      -> (result :ConsoleAssistStopResult);
}
