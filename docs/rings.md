# Ring Model, Authority, and Wire Admission

Target architecture and code-level audit for Kaijutsu's trust, isolation, and
focus boundaries. For the ordered implementation plan linking this work to
dispatch, runtime, storage, and cross-kernel testing, see
[`systemic-plan.md`](systemic-plan.md).

## Why four rings (0–3)

An earlier design note (`docs/instrument-design.md`) described the interior of
Kaijutsu as one flat cooperative space where capabilities were only
ergonomic nudges rather than security boundaries. As Kaijutsu gained external
client bridges (`claude`, `gemini`, `acp`), SSH key roles, agent enrollments,
host-only `authority.toml`, read-only `/config` mounts, and confined
`kaijutsu-kaishd` workers, the code grew real intra-kernel isolation boundaries.

Four rings match the actual enforcement seams without conflating distinct
questions:

- **Ring 0 — Host, OS, and person conservation.** Protects Kaijutsu itself,
  host databases and secrets (`kernel.db`, `auth.db`, host keys), host-only
  grant files (`rc/<character>/authority.toml`, `config-writes.toml`), person
  identity (`OwnerUserKey` / `HumanOrigin`), and OS execution isolation
  (`kaijutsu-confinement`, `kaijutsu-kaishd`).
- **Ring 1 — Kernel sequencer and principal / context isolation.** Answers
  *"who is this caller, and may they read or act in this context at all?"*
  State lives in `auth.db` and `contexts` lineage rows. Denials fail opaque
  (`"context not found"`) and never open an ask.
- **Ring 2 — Context capability ceiling and action gate.** Answers *"given an
  admitted performer in its own context, what capabilities are inside its
  ceiling and does policy or a guardian allow this action?"* Once
  `authority.toml` is universal and host `exec` leaves `kaijutsu-server`, Ring 2
  is a hard kernel-enforced boundary that a context cannot widen on its own.
- **Ring 3 — Cooperative interior (attention, curation, and timing).** Genuine
  low-friction focus inside the Ring 2 ceiling: `ToolLoaded` active schemas
  (`kj tool load`, `tool_search`), staging exclusions
  (`kj stage exclude && kj fork`), RC stance and environment notices
  (`S00-stance.md`, `S05-env.md`, `<situation>`), `[gate bump]` self-correction,
  and `hyoushigi` anticipation/fallbacks.

Separating Ring 2 from Ring 3 removes the old contradiction: hard enforcement at
Rings 0–2 is what makes cooperative freedom inside Ring 3 safe.

## Summary of rings and sanctioned crossings

| Ring | Scope and invariant | Enforcing mechanism (today and target) | Sanctioned crossings |
|---|---|---|---|
| **Ring 0** | Agents never alter Kaijutsu itself, forge person input or approvals, read or write kernel state (`kernel.db`, `auth.db`, host keys) or grant files (`authority.toml`, `config-writes.toml`), or escape OS confinement. | **Today:** `auth_db.rs` (`KeyRole::User` CLI-only), `console_assist_wire.rs` (live `auth.db` re-reads minting `OwnerUserKey` and `HumanOrigin`), `AuthorityGuard` + `ConfigWrites` (`open_beneath` with `O_NOFOLLOW`), `kj/person.rs` (`kj.person` on expanded argv), `kaijutsu-confinement` cgroup v2.<br>**Target:** Zero `ExternalExec::Allow` inside `kaijutsu-server` (all `exec` in `kaijutsu-kaishd`, optionally under a separate Unix account); live `ConfigReach` on VFS and SFTP; `openat`/`O_NOFOLLOW` `/config` writes; pre-edit `ConfigReach` checks on `FileDocumentCache`. | **1. Interactive person ask (`kj.person`):** `Origin::KjVerb` pinned to exact argv, resolved context/character UUIDs, hook file body, `--from` template snapshot, or `mcp.toml` diff digest. Routed to `live_lineage_root`; answerable only by `OwnerUserKey`; never covered by `--remember`, supervisors, or guardians; authorizes one call.<br>**2. Host-only `config-writes.toml`:** Person grants narrow `/config/...` subtrees on disk (never covers grant files; forbids links).<br>**3. `Catalog` narrow exception:** Append-only `kj price` is live today; inert tunables on existing non-guardian `backend_models` rows (`steward`) activate in Wave 3 when `kj/person.rs::is_catalog_keeper` (`UnlessCatalogInert`) turns on.<br>**4. Offline host CLI:** `kaijutsu-server init \| add-key \| set-key-role \| enroll-agent-key` and direct host edits to `authority.toml`. |
| **Ring 1** | One `Kernel` sequences mutations atomically; a caller acts only in contexts it performs (`own_seat()`) or owns via `OwnerUserKey`; SSH subsystems are role-partitioned; private `console_assist` contexts and held root-console drifts stay concealed. | **Today:** `ssh.rs::admits_subsystem` (`KeyRole::Kaishd` isolated on `kaijutsu-kaishd`), `own_seat()` / `may_input()`, `holds_context_authority`, `gate_session_mirror`, `Reader::{may_read, conceal_blocks, conceal_asks, concealed_flow}`, `contexts.senpai_ctx` reviewer walk (forbids self-review), `execution::Registry` (`boot_id` / `conn_seq` / `attach_id`).<br>**Target:** Compile-time sealed `RpcGate` in `crates/kaijutsu-server/src/rpc_admission.rs`, uniform `CallerScope` in `kj/matrix.rs`, and Wave 2B phased SSH subsystem extraction ([`ssh-subsystems.md`](ssh-subsystems.md)). | **1. Supervisor lineage governance:** Performer of `contexts.senpai_ctx` or `live_lineage_root` executes `GovernedAct` (`Move`, `Rotate`, `Archive`, `LoadTools`, `EscalateAsk`) on subordinate contexts.<br>**2. Cross-context messaging:** `drift`, `ping`, and `drive` along `contexts.senpai_ctx` (or direct actors under `supervise`). Drift into a root console lands held private (`AskOrigin::Drift`) until released by `OwnerUserKey`.<br>**3. Enrolled agent bootstrap:** `auth.db` `agent_enrollments` + `gate_seat_bootstrap` admits only `session attach\|list\|show`, `context create <self>`, `character show <self>`, and `context archive <own>` on the owner's root console.<br>**4. Execution provider dispatch:** Kernel routes parsed workspace AST and typed file RPCs over `kaishd.capnp` to the enrolled `Kaishd` key matching `(provider, workspace, generation)`. |
| **Ring 2** | Every context is bounded by `(stored ∩ (grants ∪ activated_optional)) \ revocations` from universal `authority.toml`, and every mutating or external action passes static policy plus guardian/reviewer gate with hash- and env-pinned execution (`RunCheck`). | **Today:** `authority.rs`, `ContextToolBinding`, `Broker::{call_tool_inner, check_facade, resource_standing}`, `gate_policy::evaluate`, `council::gate::consult` (council, chat `guardian`, `decisions` panel + `reviewer`), CAS-pinned `council_evidence`, `RunCheck`.<br>**Target:** Universal `authority.toml` (no unconverted mode), declarative `CapExpr` per `kj` leaf ([`verb-matrix.md`](verb-matrix.md)), universal tool-call guardian judging across broker (`builtin.*`, `external.*`, `context.<hex>.*`), ACP sidecar (`kj session gate-tool`), and gated cross-context transfers, and artifact-scoped CAS access ([`runtime-and-metabolism.md`](runtime-and-metabolism.md#3-artifact-scoped-cas-boundaries-and-retention)). | **1. Automated guardian crossing:** Uncovered actions consult the bound guardian (`council`, chat `guardian`, or `decisions` panel). `Allow` writes an auto-decision row plus CAS `council_evidence` and enforces `RunCheck`. `Bump` returns `[gate bump]` guidance inside Ring 3 up to `bump_limit` / `escalate` streak.<br>**2. Reviewer ledger ask:** Escalated bumps, `Ask`/`Report` verdicts, or judge misses open a durable ask routed along `contexts.senpai_ctx` (`decideAsk` / `kj ledger allow [--remember session\|character\|always]`). Unanimous `decisions` `kaijutsu` likely escalates to `OwnerUserKey`.<br>**3. Optional capability activation:** `OwnerUserKey` runs `kj binding allow '<cap>' '<ctx>'` for an exact entry listed in `authority.toml` `optional = [...]` (stored in `context_binding_activations`, pruned on file edit, not inherited across `kj fork`). |
| **Ring 3** | Keep active tool schemas small for prompt-cache warmth and focus, curate block history without losing audit records, and keep real-time/UI feeds non-blocking. | `mcp/loaded.rs` (`ToolLoaded`, BM25 `tool_search`, Anthropic `defer_loading`/`tool_addition`), `BlockKind::{Notification, Trace}`, `ephemeral`/`excluded` staging, RC stances (`S00-stance.md`, `S05-env.md`, `<situation>`), `FlowBus` ordered vs timing lanes. | **Self-service within Ring 2 ceiling:** `kj tool load '<name>'` (or supervisor `kj tool load -c '<actor>'`), `kj stage exclude` / `include`, and retrying a `[gate bump]` with a safer command. No privilege crossing occurs because Ring 3 cannot exceed Ring 2. |

## Relationship to `AGENTS.md` and [`ssh-subsystems.md`](ssh-subsystems.md)

The earlier stance document (`docs/instrument-design.md`) has been retired and
folded into `AGENTS.md` and this file: firm, explicit boundaries at Rings 0–2
keep Ring 3 light, scriptable, and focused. That model composes directly with
SSH subsystem isolation ([`ssh-subsystems.md`](ssh-subsystems.md)), which puts
separate privilege domains onto separate Cap'n Proto schemas and SSH channels.

## Dual-mode sunset

Putting dual-mode sunset first removes the largest source of conditional
complexity across authority, execution, and resource gating.

### 1A. Universal `authority.toml`

Retire the unconverted (`authority_latched == false`) mode where RC scripts
grant capabilities:

- **Seeded templates:** Add `assets/defaults/authority/<name>.toml` for every
  character in `seed_scripts::shipped_characters()` (18 today: `actor`,
  `assistant`, `astra`, `banto`, `chomosuke`, `claude`, `coder`, `companion`,
  `council`, `gemini`, `guardian`, `judge`, `musician`, `reviewer`, `steward`,
  `storyteller`, `supervisor`, `toolie`; 19 once `scout` lands in Wave 3), plus
  `collaborator`, `mcp`, and `person` (copied to `rc/<root_name>/authority.toml`
  by `init` and `kj character create --root`). Keeping templates outside
  `assets/defaults/rc/` preserves `seed_scripts.rs`'s invariant that
  `kaijutsu-server rc reseed` never embeds or overwrites host-only
  `authority.toml` files.
- **Offline migration tools:**
  - `kaijutsu-server authority check`: read-only report comparing every live
    character and `context_bindings` row in `kernel.db` against
    `rc/<character>/authority.toml`. Never copies accumulated runtime grants
    into a file automatically.
  - `kaijutsu-server authority seed`: writes shipped template files only for
    characters that have no `authority.toml` yet.
  - Update `contrib/deploy_check.py` and `contrib/deploy-macos.py` preflight
    checks to refuse starting if any non-internal character lacks a valid
    `authority.toml`.
- **Characters where `name != rc_dir`:** Authority files follow the character
  name, never `rc_dir` (for example `$project-coder` using `--rc 'coder'`).
  `kj character create --from` and container bootstrap scripts must either
  require a pre-existing `rc/<name>/authority.toml` or let a person explicitly
  materialize one on the host before creating the character's first context.
- **Delete dual-mode branches:**
  - Remove `would_convert`, `converted`, `character_authority_latched`,
    `context_is_converted`, and the `Ok(None)` unconverted fallback in
    `crates/kaijutsu-kernel/src/authority.rs` and
    `kernel_db/context_bindings.rs`. Every non-internal character is
    unconditionally file-governed; missing/invalid files or missing placement
    tables fail closed naming `rc/<character>/authority.toml`.
  - Remove the unconverted open-resource branch in
    `crates/kaijutsu-kernel/src/mcp/broker.rs:3250` (`resource_standing`),
    closing cross-context `context.<hex>.*` MCP resource reads.
  - Shrink `assets/defaults/rc/*/create/S10-binding.kai` down to
    `kj tool load` calls (keeping narrowing scripts such as
    `companion/fork/S25-binding.kai`).
  - Update `SshServerConfig::ephemeral` and `test_dispatcher` fixtures to seed
    `authority.toml` directly.
- **Fix open authority papercuts together with 1A:**
  - `require_cap` empty-binding error names `authority.toml`, character, and
    placement rather than blaming RC create scripts (`kj/mod.rs:845-847`).
  - `rebind_root_context_if_unbound` realizes from `authority.toml` instead of
    running RC create scripts.
  - `builtin.bindings:show` and `kj://kernel/tools` report effective
    (ceiling-cut) grants rather than raw stored rows.
  - Reject `:` in context-scoped MCP server names so revocation round-trips
    through `parse_capability`.
  - Clear the cached entry in `authority.rs::load_tracked` when the file is
    deleted so restoring identical bytes triggers a refresh check.

### 1B. Out-of-kernel host `exec`

Remove arbitrary host command execution from inside `kaijutsu-server`:

- Ship `contrib/kaijutsu-kaishd@.service` with `Delegate=cpu io memory pids`
  and `ConfinementMode::Required` for `Profile::Exec`. Running the local
  daemon under a separate `kaijutsu-work` Unix account upgrades Ring 0 from
  same-UID resource control to true OS-level isolation from `kernel.db`,
  `auth.db`, host keys, and `rc/*/authority.toml`.
- Finish `context_execution` inheritance on `kj fork` and `kj context rotate`
  plus CAS artifact staging between `kaijutsu-kaishd` and the kernel so build
  and render outputs never require direct filesystem access to the kernel's
  data directory.
- Flip `ContextShellInputs::load`
  (`crates/kaijutsu-kernel/src/runtime/context_shell.rs:78`) from
  `ExternalExec::Allow` to `ExternalExec::Deny`. In-kernel `EmbeddedKaish`
  executes only builtins, VFS mounts, and `kj`. `Capability::Exec` authorizes
  dispatching workspace commands and typed `fileEdit`/`fileWrite` RPCs to a
  `Profile::Exec` `kaijutsu-kaishd` provider.
- Replace `SshServerConfig::with_host_exec()` in integration tests with a
  loopback `kaijutsu-kaishd` fixture.
- Audit remaining `Command::new` sites: `mcp/servers/external.rs` (Ring 0
  person-gated via `mcp.toml` + `kj mcp reload`) and
  `declareContextMcpServers` (restrict host-side launching to `OwnerUserKey`,
  or delegate context-scoped stdio servers to `kaijutsu-kaishd`).

## Ring 0 `/config` and buffer seams

1. **Live `ConfigReach` closures:** Replace the snapshotted `ConfigWrites`
   value in `VfsImpl` (`crates/kaijutsu-server/src/rpc.rs:1970`) and
   `ScopedVfs` (`crates/kaijutsu-server/src/ssh.rs:1241`) with a live
   `ConfigReach` closure (`Arc<dyn Fn() -> ConfigWrites + Send + Sync>`) that
   re-reads `auth.db` and `config-writes.toml` on every mutating call.
2. **No raw VFS or SFTP writes for ungranted agent keys:** Restrict
   `Vfs.{write, create}` (`rpc.rs:7028`) and mutating forward SFTP ops to
   verified `OwnerUserKey` (or explicit host write grant) so agent keys cannot
   mutate writable host mounts outside the shell/guardian gate.
3. **Pre-edit `/config` and `Capability::Editor` checks:** Check `ConfigReach`
   and `Capability::Editor` before `editorKeys` or `editorInsert` mutates the
   shared `FileDocumentCache` buffer. Today the check runs only at
   `editorSave`, leaving a character's refused edits dirty in the shared cache
   where a person's subsequent save can flush them to disk.
4. **Descriptor-safe `/config` writes and state guards:** Use `openat` +
   `O_NOFOLLOW` (or `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`) on
   the write side of `LocalBackend` for `/config` trees (matching
   `authority.rs::open_beneath`). Pass `config.auth_db_path` rather than
   `AuthDb::default_path().parent()` into `AuthorityGuard::with_kernel_state`
   (`rpc.rs:1362`). Run `refuse_host_read` on `kj backend set --api-key-file`.

## SSH subsystems as protocol-level ring boundaries

[`ssh-subsystems.md`](ssh-subsystems.md) defines how SSH multiplexes
independent subsystem channels over one authenticated TCP connection so
`ssh.rs::subsystem_request` enforces privilege domains **before any Cap'n Proto
message parses**:

| Subsystem | Schema | Key admission | Ring boundary role |
|---|---|---|---|
| `kaijutsu-console` | `console.capnp` | Verified `KeyRole::User` root person keys only (refused at handshake for agent, sidecar, `kaishd`, and device keys) | An agent key cannot even open or address the console administration surface. |
| `kaijutsu-kaishd` | `kaishd.capnp` | `KeyRole::Kaishd` execution providers only (live today) | Isolates remote/local confined execution from general RPC and identity stores. |
| `kaijutsu-audio` | `audio.capnp` | `audio/<host>` rig daemon keys only | Pulls `AudioNodeCommands`, clock sync, and inventory feeds out of UI traffic. |
| `kaijutsu-xr` | `xr.capnp` | Enrolled headset device keys (adds `KeyRole::Device` in `auth.db` alongside `User`, `SpecializedMcp`, and `Kaishd`) | Typed `kj xr` scene commands and live queries with hard provenance and no replay hazards. |
| `kaijutsu-ui` | `ui.capnp` | Authenticated user, agent, or device keys (bounded by `Reader::may_read` and per-context admission rules) | Interactive transcript, roster, compose, board, and editor surface with a stable `WIRE_VERSION` across TUI, Android, and XR displays. |
| `sftp`, `kaijutsu-share` | SFTP | Existing session-scoped mounts and read-only `/r` reverse shares | File transfer and reverse read-only mounts. |

Compile-time `RpcGate` (**Wave 2A**) and SSH subsystem extraction (**Wave 2B**)
reinforce each other:

- **Wave 2A (`RpcGate`):** Seals `KernelImpl` inside `kaijutsu-rpc` immediately
  with zero wire break, fixing all 21 audited deviations and grouping methods
  cleanly along `T0`–`T5`.
- **Wave 2B (Subsystem split):** Extracts `xr.capnp`, `console.capnp`,
  `audio.capnp`, and `ui.capnp` onto handshake-gated SSH subsystems, while
  `RpcGate` continues enforcing `T1` private-context concealment, `T2`
  `OwnContext` (`own_seat()`) isolation, and `T3` `OwnerUserKey` compose checks inside shared
  `kaijutsu-ui`.

## Wire admission and `RpcGate`

### Admission tiers (T0–T5)

| Tier | Name | Requirement |
|---|---|---|
| **T0** | Public-authenticated liveness | Valid non-`Kaishd` SSH connection (`conn.principal`). Principal-scoped metadata only; zero context content or private metadata. |
| **T1** | Concealed read | Authenticated connection; private `console_assist` contexts (`Reader::may_read` / `hidden_contexts`) and held root-console drift bodies (`conceal_blocks`, `conceal_asks`, `concealed_flow`) withheld live per call and per stream event. |
| **T2** | Context-or-owner execution | `may_read` plus (`OwnContext(conn.principal, ctx)` or `OwnerUserKey` for `live_lineage_root(ctx)`) plus required Ring 2 facade/capability (or `EnrolledBootstrap` for the 5 own-context shapes on `executeKj`). |
| **T3** | Verified person input | Live `KeyRole::User` key for `live_lineage_root(ctx)` (or `root_console(owner)` for `consoleAssist*`), re-read from `auth.db` on every call, plus required input facade. Exception on `authorBlock`: `gate_session_mirror` for `PrincipalId::for_agent_session` into `OwnSeat` or attached `driver/<ctx>`. |
| **T4** | Ledger actor | Kernel-wide ledger operations pairing `conn.principal` with live `is_user_key()`. Enforces assigned `reviewer_id` / `live_lineage_root`, forbids self-approval, and requires `user_key == true` for `kj.person`, held console drifts, and `--remember`. |
| **T5** | Rig daemon identity | `conn.principal` is the live character matching `audio/<host>`, or holds explicit rig/sensor standing. |

### SSH subsystem deviations (S1–S4)

| Id | Surface | Current gap | Fix |
|---|---|---|---|
| **S1** | `kaijutsu-rpc` (`ssh.rs:898`) | `twoparty::VatNetwork::new` uses `ReaderOptions::default()` instead of bounded limits like `kaishd.rs`. | Configure explicit `traversal_limit_in_words` and `nesting_limit`. |
| **S2** | `sftp` (`ssh.rs:1241`) | `reader.config_writes(kernel)` is evaluated once at subsystem open; demotions or `config-writes.toml` edits do not affect open SFTP channels. | Use live `ConfigReach` closure re-checking `auth.db` and `config-writes.toml` per write. |
| **S3** | `AuthorityGuard` (`rpc.rs:1362`) | Guards `AuthDb::default_path().parent()` rather than `config.auth_db_path`, leaving custom `--auth-db` paths unguarded on `/`. | Pass `config.auth_db_path` explicitly. |
| **S4** | `kaijutsu-share` (`share.rs:116`) | Keepalive loop never re-checks `auth.db` and admits `KeyRole::Unknown` keys without enrollment. | Re-check key validity on keepalive ticks and verify principal standing. |

### Complete RPC and session deviations (1–21)

Line numbers reference `crates/kaijutsu-server/src/rpc.rs` unless another file
is named.

| # | Method / surface | Target tier | Current deviation |
|---|---|---|---|
| 1 | `resolveContextLabel @37` (`rpc.rs:2851`) | T1 | Missing `Reader::may_read` / `hidden_contexts`; probing labels leaks private assist context IDs and metadata. |
| 2 | `subscribeBlocksFiltered @10` (`rpc.rs:4615`) | T1 | Unconditionally registers every caller in `MidiExchangeRegistry`, letting any key intercept SysEx exchanges. |
| 3 | `turnInFlight @45` (`rpc.rs:4599`) | T1 | Missing `refuse_private_read`; leaks live turn state of private assist contexts. |
| 4 | `getContextCwd @40` (`rpc.rs:3041`) | T1 | Missing `refuse_private_read`; leaks existence and host `cwd` of private assist contexts. |
| 5 | `getInputState @16` (`rpc.rs:4357`) | T1 / T3 | Missing `refuse_private_read`; leaks existence and mutation `version` of private assist contexts. |
| 6 | `getKjCommandCatalog @43` (`rpc.rs:3486`) | T1 | Missing `refuse_private_read`. |
| 7 | `joinContext @6`, `getContextId @7` (`rpc.rs:2920`, `4120`) | T1 | Missing `refuse_private_read`; any caller can join a private assist context ID (and heal an archived one into `DriftRouter`). |
| 8 | `getToolSchemas @3` (`rpc.rs:1979`) | T2 | Missing `refuse_private_read` and `holds_context_authority`; unjoined callers allocate throwaway UUIDs. |
| 9 | `setLastContext @30`, `getClientView @31` (`rpc.rs:4197`, `4221`) | T0 (principal-scoped) | Keyed by bare `clientId`; any agent key can read or overwrite another principal's window state. Key by `(conn.principal, client_id)`. |
| 10 | `driftQueue @18`, `driftCancel @19` (`rpc.rs:4144`, `4175`) | T2 | **Critical:** Zero authz or concealment; dumps all staged drifts kernel-wide and lets any key cancel any `stagedId`. |
| 11 | `executeKj @42` (`rpc.rs:3426`) | T2 / T1 quiet / Enrolled | Non-quiet calls skip `check_shell_facade`. Downstream `kj/session.rs` `session attach` early-returns existing live bindings without checking `binding_is_own`. |
| 12 | `completeBlock @39` (`rpc.rs:4934`) | T2 / T3 | **Critical:** Completely ungated; any key can set `exit_code` and `status` on any block in any context. |
| 13 | `setBlockExcluded @12` (`rpc.rs:5189`) | T2 / T3 | **Critical:** Checks `require_curatable` only; any key can exclude or include blocks in any live context. |
| 14 | `moveBlock @13` (`rpc.rs:5222`) | T2 / T3 | **Critical:** Completely ungated; no `gate_input`/`own_seat`, no `require_curatable`, no `refuse_private_read`. |
| 15 | `setContextCwd @41` (`rpc.rs:3060`) | T2 | **Critical:** No caller authz; any key can overwrite any context's durable `cwd`. |
| 16 | `commitCapture @33` (`rpc.rs:4980`) | T2 (`commit_capture`) | Checks `check_facade` only; misses `gate_shell` (`gate_input` or `own_seat`). |
| 17 | `prompt @4` (`rpc.rs:2555`) | T3 (`submit_input`) | Skips `check_facade("submit_input")`, bypassing `authority.toml` when that facade is absent or revoked. |
| 18 | `replAttach @55`, `replExec @56` (`rpc.rs:3180`, `3227`) | T3 | `ReplSession` pins `ShellIdentity.session` to the opening connection, breaking `session_acts_as_owner` after reconnect; `replExec` skips `check_shell_facade`, `PostCall` hooks, and receipts. |
| 19 | `editorOpen @24`..`Insert @47` (`rpc.rs:2070`–`2285`) | T2 / T3 (`editor` + `ConfigReach`) | Never checks `Capability::Editor`; `editorKeys`/`editorInsert` mutate shared `/config` buffers before `editorSave` checks `ConfigReach`. |
| 20 | `reportClockEstimate @34`, `reportMidiPresence @35` (`rpc.rs:5045`, `5068`) | T5 | Ungated; any key can spoof rig MIDI presence or clock slews. Require `OwnerUserKey`, `audio/<host>`, or joined context with `transport`/`listen`. |
| 21 | `Vfs.{write @1, create @2}` (`rpc.rs:7028`, `7060`) | Live `ConfigReach` + T3 | Snapshots `ConfigWrites` once in `Kernel.vfs()`; non-person agent keys bypass `Capability::Editor` / `builtin.file:write` on writable host mounts. |

Also close these companion non-`rpc.rs` gaps in Wave 2:

- **`approval_resume.rs`:** Record `(asking_key_fingerprint, allowed_by_user_key)`
  on asks/redemptions so revoking one of two enrolled keys stops its held
  create, and person-approved commands replay with accurate owner standing
  instead of a synthetic session with no key.
- **`getAsk @50` concealment (`crates/kaijutsu-kernel/src/ledger_view.rs:97-112`):**
  `conceal_asks` redacts `detail.summary` only; redact `decided_by`,
  `reassignments`, `label`, `exec_source`, `cwd`, and `env` on concealed private
  refusal asks.

### Compile-time sealed `RpcGate` (`crates/kaijutsu-server/src/rpc_admission.rs`)

Remove direct `&Kernel` and `&SharedBlockStore` fields from `KernelImpl` so an
ungated handler cannot compile:

```rust
// crates/kaijutsu-server/src/rpc.rs
struct KernelImpl {
    // Private to `rpc_admission`; handlers cannot obtain `&Kernel`,
    // `&SharedBlockStore`, or `&KernelDb` without an `admit_*` constructor.
    gate: rpc_admission::RpcGate,
}

pub(crate) enum FacadeReq {
    None,
    Shell,
    SubmitInput,
    EditInput,
    CommitCapture,
}

impl RpcGate {
    /// T0: Liveness and principal-scoped metadata only.
    pub fn admit_liveness(&self) -> LivenessGuard<'_>;

    /// T1: Global concealed reads (applies `Reader::hidden_contexts` / `conceal_asks`).
    pub fn admit_global_read(&self) -> Result<GlobalReadGuard<'_>, capnp::Error>;

    /// T1: Context reads (runs `Reader::may_read` first; conceals held drifts).
    pub fn admit_context_read(&self, ctx: ContextId) -> Result<ContextReadGuard<'_>, capnp::Error>;

    /// T2: `may_read` + (`gate_input` || `own_seat`) + `FacadeReq`.
    pub async fn admit_context_or_owner(
        &self,
        ctx: ContextId,
        facade: FacadeReq,
    ) -> Result<ContextActGuard, WireAdmissionError>;

    /// T3: Live `KeyRole::User` + `live_lineage_root` + `FacadeReq`; mints `OwnerUserKey`.
    pub async fn admit_owner_input(
        &self,
        ctx: ContextId,
        facade: FacadeReq,
    ) -> Result<OwnerInputGuard, WireAdmissionError>;

    /// T3b: `consoleAssist*`; mints `(PrincipalId, HumanOrigin)`.
    pub fn admit_console_owner(
        &self,
        console: ContextId,
    ) -> Result<ConsoleOwnerGuard, ConsoleAssistRefusal>;

    /// T4: Ledger operations pairing `principal` with live `is_user_key()`.
    pub fn admit_ledger_actor(&self) -> LedgerActorGuard;

    /// T5: Verified `audio/<host>` rig daemon identity.
    pub fn admit_audio_node(&self, node: &str, rpc: &str) -> Result<AudioNodeGuard, capnp::Error>;
}
```

Any new method added to `impl kernel::Server for KernelImpl` must declare its
tier by choosing one constructor; block mutation methods live only on
`ContextActGuard` and `OwnerInputGuard`, and context reads live only on
`ContextReadGuard` / `GlobalReadGuard`.

## Universal tool-call guardians: accidental leakage and flexible policy

Today `council::gate::eligible`
(`crates/kaijutsu-kernel/src/council/gate.rs:1828-1836`) returns `true` only
for `Origin::ShellGate` and gate-policy `Origin::Hook` asks targeting `shell`.
Every non-shell MCP tool call bypasses model judges and lands on a person's
queue, concentrating approval fatigue on external tool surfaces.

Our strategy puts **every broker-dispatched and sidecar-gated tool call** behind
one uniform `PreCall` guardian seam — not only `shell` or external MCP. Every
`Broker::call_tool_inner` dispatch (`builtin.*`, `external.*`, and
`context.<hex>.*`) already traverses one `PreCall` hook chain
(`crates/kaijutsu-kernel/src/mcp/broker.rs:2383`, where `settle_escalation`
currently passes `council: false`), and ACP sidecars route through
`kj session gate-tool` into the same `Origin::Hook` path.

### Two-tier execution

- **Fast static tier (`gate.toml` + `ContextToolBinding`):** Pure
  workspace-local reads (`builtin.file:read`, `tool_search`, read-only `kj`
  leaves) pass in microseconds with zero model call unless a character's policy
  explicitly opts them into review.
- **Guardian / Decisions tier (`JudgedAction::ToolCall`):** Any uncovered call
  — or any tool matched by a `[global]`, `[rc.<dir>]`, or `[character.<name>]`
  policy rule — passes `council: true` in `settle_escalation` and routes to
  `council::gate::consult` with `# Stated bounds`, `# Transcript`
  (trusted-author provenance), `# Tool call` (`instance`, `tool`, canonical
  JSON args, egress class, and server `ToolAnnotations` labeled as **untrusted
  server claims**), and `# Recent commands`.

### Honest threat model and composable policy

Tool-call guardians are **not** claimed to be 100% adversarial covert-channel
data-loss prevention. They serve two practical goals:

1. **Catching accidental exfiltration and inadvertent leakage:** Flagging real
   home paths, private `*.ts.net` hostnames, tokens, or internal transcripts
   pasted accidentally into web searches, issue trackers, webhooks, or external
   MCP calls — which also catches common opportunistic prompt-injection exfil.
2. **Making any policy easy to attach:** Because every tool call enters the same
   seam, adding an operational rule (anonymization hygiene, workspace/branch
   bounds, read-before-write discipline, cost or scope limits) takes a short
   Markdown guardian profile or `questions.toml` item rather than new Rust code.

### Target implementation (Wave 3)

1. Generalize gate evidence from a shell submission to:
   ```rust
   pub enum JudgedAction {
       Shell(ShellSubmission),
       ToolCall(ToolCallSubmission),
       CrossContext(CrossContextTransfer),
   }
   ```
2. Widen `council::gate::eligible` to include:
   - `Origin::Hook` `PreCall` escalations from both in-kernel
     `Broker::settle_escalation` (passing `council: true`) and ACP sidecar
     `kj session gate-tool`.
   - Gated `Origin::Drift` / `Origin::Board` transfers when enabled by policy.
3. Reuse the existing `questions.toml` set (`kaijutsu`, `inside`, `fits`,
   `loses`, `leaks`, `hijacked`, `shown`, `harm`), `[judge]` bumper/streak
   settings, CAS `council_evidence` pinning, and `kj gate replay`.
4. Keep Ring 0 non-negotiable: `Origin::KjVerb` (`kj.person`),
   `Origin::ConsoleAssist`, and unanimous `decisions` `kaijutsu` likely answers
   always escalate strictly to `OwnerUserKey`.

### Provider-hosted tools boundary

Provider-hosted tools (`web_search`, `web_fetch`, `google_search`; see
[`hosted-tools.md`](hosted-tools.md)) execute inside the provider's own
sampling loop without returning to the kernel before the query leaves. Contexts
where per-query leakage review matters (such as `scout`) should therefore use
broker-dispatched search/fetch MCP tools (judged at `PreCall` before leaving
the host) or tight `--allow-domain` allowlists with no private mounts or
credentials in context.
