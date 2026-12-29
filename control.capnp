@0x9cb7cb56b82b06f1;

using Common = import "/common.capnp";

# Kaijutsu Control RPC Schema (Protocol v2)
# Carried exclusively on the `kaijutsu-control` SSH subsystem. Admits live
# `KeyRole::User`, enrolled `KeyRole::Agent`, and enrolled control-surface
# `KeyRole::Device` keys.
#
# Carries T4 approval-ledger review/decisions, automatic `mcp-<owner>` session
# binding, and compact operator/device status & action surfaces.
# `kj.person`, `--remember`, and held root-console drifts still require a live
# `KeyRole::User` key checked in auth.db on every call.

# ── Typed approval ledger (docs/approval-identity.md) ──────────────────────

enum AskOrigin {
  hook @0;
  hookResult @1;
  shellGate @2;
  kjVerb @3;
  drift @4;
  refusal @5;
  board @6;
}

struct PrincipalRef {
  id @0 :Data;
  name @1 :Text;
}

struct AskSummary {
  requestId @0 :Text;
  status @1 :Common.AskStatus;
  origin @2 :AskOrigin;
  contextId @3 :Data;
  description @4 :Text;
  statements @5 :List(Text);
  requester @6 :PrincipalRef;
  performer @7 :PrincipalRef;
  reviewer @8 :PrincipalRef;
  createdAtMs @9 :Int64;
  decidedAtMs @10 :Int64;
  hasDecidedAt @11 :Bool;
  toolCallBlockId @12 :Common.BlockId;
  lineageRoot @13 :PrincipalRef;
  hasExecSource @14 :Bool;
}

struct AskEnv {
  name @0 :Text;
  value @1 :Text;
}

struct AskDecision {
  decidedBy @0 :PrincipalRef;
  option @1 :Text;
  rememberScope @2 :Text;
  autoReason @3 :Text;
}

struct AskReassignment {
  from @0 :PrincipalRef;
  to @1 :PrincipalRef;
  by @2 :PrincipalRef;
  atMs @3 :Int64;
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
  decision @8 :AskDecision;
  redeemedAtMs @9 :Int64;
  hasRedeemedAt @10 :Bool;
  publicationAbandoned @11 :Text;
  reassignments @12 :List(AskReassignment);
}

enum AskView {
  queue @0;
  history @1;
}

struct AskFilter {
  view @0 :AskView;
  status @1 :Common.AskStatus;
  hasStatus @2 :Bool;
  origin @3 :AskOrigin;
  hasOrigin @4 :Bool;
  sinceMs @5 :Int64;
  hasSince @6 :Bool;
  limit @7 :UInt32;
  hasLimit @8 :Bool;
}

enum AskVerdict {
  allow @0;
  deny @1;
  promptCancelled @2;
}

enum RememberScope {
  session @0;
  always @1;
  character @2;
}

struct Remember {
  scope @0 :RememberScope;
  family @1 :Bool;
}

struct RememberResult {
  learned @0 :Bool;
  note @1 :Text;
}

enum AskAnswerFailureKind {
  notFound @0;
  notReviewer @1;
  alreadyAnswered @2;
  archived @3;
  refused @4;
}

struct AskAnswered {
  summary @0 :AskSummary;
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

interface LedgerEvents {
  # Next free ordinal: 1.
  onAsks @0 (generation :Int64, asks :List(AskSummary)) -> ();
}

# ── Automatic `mcp-<owner>` session binding ────────────────────────────────

struct BindSessionRequest {
  agent @0 :Text;
  sessionKey @1 :Text;
  subagentId @2 :Text;     # Empty for top-level session.
  subagentType @3 :Text;   # Optional subagent descriptor; empty when unset.
  originHost @4 :Text;     # Advisory client hostname; empty when unknown.
}

struct SessionBinding {
  contextId @0 :Data;      # 16-byte ContextId placed under `mcp-<owner>`.
  label @1 :Text;
  ownerPrincipal @2 :Data; # 16-byte PrincipalId of the enrolled owner.
  created @3 :Bool;        # True when a fresh context was minted.
}

struct BindSessionOutcome {
  union {
    bound @0 :SessionBinding;
    refused @1 :Text;
  }
}

# ── Handshake & Control capability ─────────────────────────────────────────

interface ControlWorld {
  whoami @0 () -> (identity :Common.Identity);

  # Exact CONTROL_WIRE_VERSION match required; mismatch returns both versions.
  bindControl @1 (trace :Common.TraceContext, wireVersion :UInt32)
      -> (control :Control, kernelId :Data, wireVersion :UInt32);
}

interface Control {
  # Next free ordinal: 7.

  ping @0 (trace :Common.TraceContext)
      -> (kernelId :Data, serverTimeMs :UInt64, serverTimeNs :UInt64);

  # Approval ledger (T1 concealed reads + T4 reviewer/owner decisions).
  listAsks @1 (filter :AskFilter, trace :Common.TraceContext)
      -> (generation :Int64, asks :List(AskSummary), total :UInt64);
  getAsk @2 (requestId :Text, trace :Common.TraceContext)
      -> (ask :AskDetail);
  decideAsk @3 (requestId :Text, verdict :AskVerdict, remember :Remember, trace :Common.TraceContext)
      -> (outcome :AskAnswerOutcome);
  escalateAsk @4 (requestId :Text, to :Data, trace :Common.TraceContext)
      -> (outcome :AskAnswerOutcome);
  subscribeLedgerEvents @5 (callback :LedgerEvents, sinceGeneration :Int64);

  # Automatic zero-toil `mcp-<owner>` session binding (enrolled agent keys).
  bindSession @6 (request :BindSessionRequest, trace :Common.TraceContext)
      -> (outcome :BindSessionOutcome);
}
