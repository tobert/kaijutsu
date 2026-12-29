# Ring Model, Authority, and Wire Admission

Status: built. This describes Kaijutsu's trust, isolation, and focus
boundaries as the code enforces them. Open work is in
[issues.md](issues.md).

The boundaries cover six composable agent parts: identity and model slots,
history versus hydrated conversation, lifecycle scripts, permission versus
loaded tools, inference and execution placement, and the track clock plus the
supervisor edge. Outer rings (Rings 0 to 2) enforce uniform conservation laws
with explicit, auditable crossings so the cooperative interior (Ring 3) stays
light, scriptable, and cache-warm.

## Why four rings (0–3)

The rings match the enforcement seams in the code and keep four questions
separate:

- **Ring 0, host, OS, and person conservation.** Protects Kaijutsu itself,
  host databases and secrets (`kernel.db`, `auth.db`, host keys), host-only
  grant files (`rc/<character>/authority.toml`, `config-writes.toml`), person
  identity (`OwnerUserKey` / `HumanOrigin`), and OS execution isolation
  (`kaijutsu-confinement`, `kaijutsu-kaishd`).
- **Ring 1, kernel sequencer and principal or context isolation.** Answers
  *"who is this caller, and may they read or act in this context at all?"*
  State lives in `auth.db` and `contexts` lineage rows. Denials fail opaque
  (`"context not found"`) and never open an ask.
- **Ring 2, context capability ceiling and action gate.** Answers *"given an
  admitted performer in its own context, what capabilities are inside its
  ceiling and does policy or a guardian allow this action?"* A context cannot
  widen this boundary on its own.
- **Ring 3, cooperative interior (attention, curation, and timing).**
  Low-friction focus inside the Ring 2 ceiling: `ToolLoaded` active schemas
  (`kj tool load`, `tool_search`), staging exclusions
  (`kj stage exclude && kj fork`), rc stance and environment notices
  (`S00-stance.md`, `S05-env.md`, `<situation>`), `[gate bump]` self-correction,
  and `hyoushigi` anticipation and fallbacks.

Enforcement at Rings 0 to 2 is what makes cooperative freedom inside Ring 3
safe.

## Summary of rings and sanctioned crossings

| Ring | Scope and invariant | Enforcing mechanism | Sanctioned crossings |
|---|---|---|---|
| **Ring 0** | Agents never alter Kaijutsu itself, forge person input or approvals, read or write kernel state (`kernel.db`, `auth.db`, host keys) or grant files (`authority.toml`, `config-writes.toml`), or escape OS confinement. | `auth_db.rs` (roles are set by the host CLI only), `console_assist_wire.rs` (live `auth.db` re-reads minting `OwnerUserKey` and `HumanOrigin`), `AuthorityGuard` and live `ConfigReach` on VFS, SFTP, and editor writes, `kj/person.rs` (`kj.person` on expanded argv), `ExternalExec::Deny` on in-kernel shells, `kaijutsu-confinement` cgroup v2. | **1. Interactive person ask (`kj.person`):** `Origin::KjVerb` pinned to the exact argv, resolved context and character UUIDs, and the content being approved. Routed to `live_lineage_root`; answerable only by `OwnerUserKey`; never covered by `--remember`, supervisors, or guardians; authorizes one call.<br>**2. Host-only `config-writes.toml`:** A person grants narrow `/config/...` subtrees on disk (never grant files; links are refused).<br>**3. `catalog` exception:** `kj price` appends, and inert settings on existing non-guardian, non-judge `backend_models` rows (`UnlessCatalogInert`).<br>**4. Offline host CLI:** `kaijutsu-server init`, `add-key`, `set-key-role`, `enroll-agent-key`, `authority seed`, and direct host edits to `authority.toml`. |
| **Ring 1** | One kernel sequences mutations atomically; a caller acts only in contexts it performs (`own_seat()`) or owns via `OwnerUserKey`; supervisor subtrees separate swarm and `mcp-<owner>` contexts; SSH subsystems are role-partitioned; private `console_assist` contexts, `isolated-*` contexts, and held root-console drifts stay concealed. | `ssh.rs::admits_subsystem`, `rpc_admission.rs::RpcGate`, `CallerScope` in `kj/matrix.rs`, `own_seat()` / `may_input()`, `holds_context_authority`, `gate_session_mirror`, `Reader::{may_read, conceal_blocks, conceal_asks, concealed_flow}`, the `contexts.senpai_ctx` reviewer walk (no self-review), `<kind>/<name>` peer nicks (`tui/<user>`, `mcp/<label>`, `driver/<ctx>`, `audio/<host>`), `execution::Registry` (`boot_id` / `conn_seq` / `attach_id`). | **1. Supervisor lineage governance:** The performer of `contexts.senpai_ctx` or `live_lineage_root` may drive or configure subordinate contexts.<br>**2. Cross-context messaging:** `drift`, `ping`, and `drive` along the supervisor edge. A drift into a root console is held private (`AskOrigin::Drift`) until `OwnerUserKey` releases it.<br>**3. Enrolled agent bootstrap:** An `agent_enrollments` row plus `gate_seat_bootstrap` admits only `session attach\|list\|show`, `context create <own>`, `character show <own>`, and `context archive <own>` on the owner's root console.<br>**4. Execution provider dispatch:** The kernel routes parsed workspace programs and typed file RPCs over `kaishd.capnp` to the enrolled `Kaishd` key matching `(provider, workspace, generation)`. |
| **Ring 2** | Every non-internal character is bounded by `(stored ∩ (grants ∪ activated_optional)) \ revocations` from its `authority.toml`; external, cross-context, and mutating actions pass static policy and, where policy requires it, a guardian or reviewer. | `authority.rs`, `ContextToolBinding`, `Broker::{call_tool_inner, check_facade, resource_standing}`, `gate_policy::evaluate`, `council::gate::consult`, CAS-pinned `council_evidence`, `RunCheck`, `VERB_MATRIX`, revision-scoped artifact access ([artifacts.md](artifacts.md)). | **1. Automated guardian crossing:** See [Universal tool-call guardians](#universal-tool-call-guardians-accidental-leakage-and-flexible-policy). `Allow` writes an auto-decision row plus CAS `council_evidence` and enforces `RunCheck`. `Bump` returns `[gate bump]` guidance up to `bump_limit` or the `escalate` streak.<br>**2. Reviewer ledger ask:** Escalated bumps, `Ask` and `Report` verdicts, and judge misses open a durable ask routed along the supervisor edge (`decideAsk`, `kj ledger allow [--remember session\|character\|always]`).<br>**3. Optional capability activation:** `OwnerUserKey` runs `kj binding allow '<cap>' '<ctx>'` for an exact entry in `authority.toml` `optional = [...]` (stored in `context_binding_activations`, pruned on file edit, not inherited across `kj fork`). |
| **Ring 3** | Keep active tool schemas small for prompt-cache warmth and focus, curate block history without losing audit records, and keep real-time and UI feeds non-blocking. | `mcp/loaded.rs` (`ToolLoaded`, `kj tool load`), BM25 `tool_search` and `kj tool search`, `kj tool show`, `BlockKind::{Notification, Trace}`, ephemeral and excluded blocks, rc stances, `FlowBus` ordered and timing lanes. Provider-native deferred loading is unbuilt ([tools.md](tools.md)). | **Self-service within the Ring 2 ceiling:** `kj tool load '<name>'` (or a supervisor's `kj tool load -c '<actor>'`), `kj stage exclude` / `include`, and retrying a `[gate bump]` with a safer command. Ring 3 cannot exceed Ring 2. |

## Relationship to `AGENTS.md` and [`ssh-subsystems.md`](ssh-subsystems.md)

`AGENTS.md` states the stance: firm, explicit boundaries at Rings 0 to 2 keep
Ring 3 light, scriptable, and focused. SSH subsystem isolation
([ssh-subsystems.md](ssh-subsystems.md)) puts separate privilege domains onto
separate Cap'n Proto schemas and SSH channels.

## Supervisor subtrees, MCP session binding, and isolated contexts

Three Ring 1 mechanisms align the context graph with the trust model:

1. **Supervisor tree as compartments.** Under a person's root console,
   contexts partition into `contexts.senpai_ctx` subtrees: internal swarm
   trees, the owner's `mcp-<owner>` hub (`characters.mcp_hub_ctx`) for external
   bridges, and personal contexts. Governance flows down the edge; asks and
   `done` climb up.
2. **MCP session binding.** `kaijutsu-mcp` names its session from a hook event
   or the host's session descriptor (or explicit `--session` / `--peer`), so an
   agent never handles context IDs. `kj session attach` (which
   `Control.bindSession` also runs) places a new session's context under the
   `mcp-<owner>` hub as both `forked_from` and supervisor when the caller's
   console has a live hub. `agent_session_lru` bounds the retained bindings.
3. **List filters and isolated contexts.** Labels starting `private-` are
   hidden from `kj context list` and `kj session list`; `--all` reveals them
   only to `OwnerUserKey`. A context is isolated when created with
   `--isolated` or labeled `isolated-*`: other callers get
   `"context not found"` from block tools, searches, joins, and listings, and
   `kj drift` refuses transfers into and out of it unless its owner's `user`
   key invokes it directly.

## Universal `authority.toml`

Every non-internal character is governed by `rc/<character>/authority.toml`.
A missing or invalid file, or a missing placement table, fails closed and names
the file. See [character-authority.md](character-authority.md).

- Templates for shipped characters, `collaborator`, `mcp`, and `person` live
  in `assets/defaults/authority/`. `init` and `kj character create --root` copy
  `person.toml` when the root has no file. `rc reseed` never writes
  `authority.toml`.
- `kaijutsu-server authority check` reports each live character's stored
  bindings against its file and exits non-zero if a file is missing or invalid.
  `authority seed` writes templates only for characters that have never been
  governed by a file. The deploy tools run the check.
- The file follows the character name, never the rc directory. A character
  whose name differs from its rc directory needs a person to write its file
  before its first context.

## Out-of-kernel host `exec`

`kaijutsu-server` runs no arbitrary host commands:

- In-kernel `EmbeddedKaish` shells use `ExternalExec::Deny` and execute
  builtins, VFS mounts, and `kj`. `Capability::Exec` authorizes dispatching
  workspace programs and typed `fileEdit` / `fileWrite` RPCs to a
  `Profile::Exec` `kaijutsu-kaishd` provider ([kaishd.md](kaishd.md)).
- `kj fork` and `kj context rotate` inherit the execution binding.
- The remaining server-side subprocess path is configured MCP stdio servers
  (`mcp.toml`, `kj mcp reload`). `declareContextMcpServers` requires
  `OwnerUserKey`.
- Hard OS isolation from kernel state comes from running the daemon under a
  separate Unix account, as `contrib/kaijutsu-kaishd@.service` does with
  `kaijutsu-work`. On one account, confinement is resource control only.

## Ring 0 `/config` and buffer seams

- **Live `ConfigReach`.** VFS, forward SFTP, and editor writes re-read
  `auth.db` and `config-writes.toml` on every mutating call. Read-only `/r`
  reverse shares are a separate path.
- **Agent keys do not write through RPC or SFTP.** `Vfs.{write, create}` and
  mutating forward SFTP operations outside `/config` require `OwnerUserKey`,
  so an agent key cannot write a host mount around the shell and guardian gate.
- **Pre-edit checks.** `editorKeys` and `editorInsert` check
  `Capability::Editor`, the current writer, and `ConfigReach` before they
  change the shared buffer, and `editorSave` checks again.
- **Descriptor-safe writes and state guards.** `/config` writes walk parents
  with `openat` and `O_NOFOLLOW`. `AuthorityGuard` hides the data directory and
  the directory of the configured `auth.db`. `kj backend set --api-key-file`
  refuses those paths too.

## SSH subsystems as protocol-level ring boundaries

`ssh.rs` decides which subsystem a key may open before any Cap'n Proto message
parses, and each interface has its own schema. The table of subsystems, keys,
and purposes is in [ssh-subsystems.md](ssh-subsystems.md). Version rules are in
[schema/README.md](../schema/README.md). Inside a subsystem, `RpcGate` enforces
the admission tiers below.

## Wire admission and `RpcGate`

[`rpc_admission.rs`](../crates/kaijutsu-server/src/rpc_admission.rs) owns
`RpcGate`. `KernelImpl` holds nothing else, so a handler reaches the kernel only
through an `admit_*` constructor, and each guard exposes only its tier's
operations. `FacadeReq` has no empty variant, so a mutating helper cannot skip
its facade check. `RPC_INVENTORY` lists every active method and callback with
its tier, and a test checks it against the schemas. A new method adds an entry
there and picks a constructor.

### Admission tiers (T0–T5)

| Tier | Name | Requirement |
|---|---|---|
| **T0** | Public-authenticated liveness | Valid non-`Kaishd` SSH connection (`conn.principal`). Principal-scoped metadata only; zero context content or private metadata. |
| **T1** | Concealed read | Authenticated connection; private `console_assist` and `isolated` contexts (`Reader::may_read` / `hidden_contexts`) and held root-console drift bodies (`conceal_blocks`, `conceal_asks`, `concealed_flow`) withheld live per call and per stream event. |
| **T2** | Context-or-owner execution | `may_read` plus (`OwnContext(conn.principal, ctx)` or `OwnerUserKey` for `live_lineage_root(ctx)`) plus required Ring 2 facade/capability (or `EnrolledBootstrap` for the own-context bootstrap shapes on `executeKj`). |
| **T3** | Verified person input | Live `KeyRole::User` key for `live_lineage_root(ctx)` (or `root_console(owner)` for `consoleAssist*`), re-read from `auth.db` on every call, plus required input facade. Separate paths (never mixed into `T3`): `gate_session_mirror` for `PrincipalId::for_agent_session` into its own context or attached `driver/<ctx>`, and `mcp-<owner>` bootstrap on `kaijutsu-control`. |
| **T4** | Ledger actor | Kernel-wide ledger operations pairing `conn.principal` with live `is_user_key()` (on `kaijutsu-control`). Enforces assigned `reviewer_id` / `live_lineage_root`, forbids self-approval, and requires `user_key == true` for `kj.person`, held console drifts, and `--remember`. |
| **T5** | Rig daemon identity | A live `audio` or `user` key whose principal is the verified live `audio/<host>` character (never passive `listen` or a mere context join). `reportClockEstimate` also accepts the context owner's `user` key. |

### Approval is never delegated identity

An answerer's `user` key never supplies missing caller authority, and a
redemption never runs as the reviewer. An executable ask records its exact
original admission (`approval_admissions`): owner key, own context, enrolled
key and fingerprint, or kernel model. Redemption revalidates that admission,
the target, the performer, and the provider, and refuses when any of them is
absent, changed, or revoked, even if another valid key exists. Concealed
private refusal asks have their decider, reassignments, label, source, cwd, and
environment redacted from `getAsk`.

## Universal tool-call guardians: accidental leakage and flexible policy

Broker tool calls and ACP sidecar requests (`kj session gate-tool`) pass one
pre-dispatch classifier
([`council/tool_action.rs`](../crates/kaijutsu-kernel/src/council/tool_action.rs))
before anything touches disk or leaves the host. The kernel shell tools are the
exception: they go through the shell gate, which reads the parsed program.

### Pre-dispatch outcomes

- **Hard denials and person holds are final.** Ring 1 and Ring 2 denials,
  `gate.toml` `deny`, learned denials, and person holds (`Origin::Drift`,
  `Origin::Board`, `Origin::KjVerb`, `Origin::ConsoleAssist`) are never released
  by a guardian. `PreCall` hooks run before any guardian or ask sees the
  arguments.
- **Static allow.** Local reads and other `builtin.*` tools the binding grants
  run without a model call unless a `gate.toml` rule asks or denies.
- **Advisory review.** An ordinary in-workspace `builtin.file` `edit` or `write`
  runs at once; a bounded background guardian check follows and reports alarms.
- **Synchronous review.** `gate.toml` `ask`, sensitive repository control files
  and paths that escape the workspace, and uncleared external MCP,
  cross-context, outbound-network, and sidecar calls wait for a decision. A
  bound chat guardian or decisions reviewer judges the call; a context bound to
  a council, or to no judge, gets a reviewer ask.

`PreCall` inspects outbound arguments and destinations only. It cannot inspect
tool results. Server `ToolAnnotations` are untrusted claims.

A unanimous likely `kaijutsu` answer from a decisions panel goes to a person.

`JudgedAction::OutboundTransfer`, a check on cross-context transfers before
delivery, is a type with no caller ([issues.md](issues.md)).

### Honest threat model and composable policy

Tool-call guardians are **not** claimed to be 100% adversarial covert-channel
data-loss prevention. They serve two practical goals:

1. **Catching accidental exfiltration and inadvertent leakage:** Flagging real
   home paths, private `*.ts.net` hostnames, tokens, or internal transcripts
   pasted accidentally into web searches, issue trackers, webhooks, or external
   MCP calls, which also catches common opportunistic prompt-injection
   exfiltration.
2. **Making any policy easy to attach:** Because tool calls enter one seam,
   adding an operational rule (anonymization hygiene, workspace and branch
   bounds, read-before-write discipline, cost or scope limits) takes a short
   Markdown guardian profile rather than new Rust code.

### Provider-hosted tools boundary

Provider-hosted tools (`web_search`, `web_fetch`, `google_search`; see
[Hosted tools](tools.md#hosted-tools)) execute inside the provider's own
sampling loop without returning to the kernel before the query leaves. Contexts
where per-query leakage review matters (such as `scout`) should therefore use
broker-dispatched search and fetch MCP tools (judged at `PreCall` before leaving
the host) or tight `--allow-domain` allowlists with no private mounts or
credentials in context.
