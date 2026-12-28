# Unified `kj` Verb Matrix and Character Specialization

Target design replacing four overlapping `kj` authorization tables with one
declarative matrix verified against the `clap::Command` tree. Part of
[`systemic-plan.md`](systemic-plan.md) (Wave 3) and Ring 0–2 enforcement in
[`rings.md`](rings.md).

## Problem: the current 4-way split

Today, deciding whether a `kj` call may run, needs `--confirm`, or waits for a
person is split across four places that drift out of sync:

1. **`crates/kaijutsu-kernel/src/kj/effect.rs`:** `Classify::effect()`
   returning `Effect`, `QUIET_READS`, and `seat_bootstrap`.
2. **`crates/kaijutsu-kernel/src/kj/house.rs`:** coarse **top-level-only**
   `HOUSE_VERBS`, `SUPERVISOR_VERBS`, `WORKER_VERBS`, `allows_without_catalog`,
   and imperative `require_non_catalog_entry` calls scattered through `rc.rs`,
   `config.rs`, `character.rs`, `backend.rs`, and `gate_cmd.rs`.
3. **`crates/kaijutsu-kernel/src/kj/person.rs`:** a separate `VERBS` table,
   `CATALOG_EDIT`, and `refusal_before_the_ask` (lines 640–779), which
   re-implements handler capability checks so unpermitted callers do not open
   spurious person asks.
4. **`crates/kaijutsu-kernel/src/kj/mod.rs`:** `destroy_refusal` (line 519),
   which duplicates handler capability checks a third time before returning
   `KjResult::Latch`, plus per-handler `require_cap` calls.

Concrete bugs caused by this split:

- `kj transport list` is unreachable for contexts without `transport` even though
  the handler wants read-only listing open: top-level
  `house::allows("transport")` blocks the entire verb first.
- A `claude` session context cannot run `kj session attach --subagent` because its
  binding omits `house`.
- Worker verbs (`block`, `drift`, `context`, `stage`, `watch`, `cache`) skip
  `verb_restrictions` in `KjDispatcher::dispatch` (`kj/mod.rs:494`), relying on
  wire gates or ad-hoc handler checks for `holds_context_authority`.

## Design: `crates/kaijutsu-kernel/src/kj/matrix.rs`

Consolidate effect, caller-context scope, capability expression, Ring 0 person
rule, and builtin gate fast-path into one static slice `VERB_MATRIX: &[VerbSpec]`
keyed by canonical space-joined `clap` leaf path.

```rust
pub struct VerbSpec {
    /// Canonical clap leaf path, e.g. "backend model set", "audio render".
    pub leaf: &'static str,
    /// Effect: Read, Write, Destroy, or flag-conditional (e.g. `--out`, `--dry-run`).
    pub effect: EffectRule,
    /// Ring 1 caller-to-context relationship checked before spending any loadout.
    pub caller_scope: CallerScope,
    /// Ring 2 capability expression evaluated over effective `ContextToolBinding`.
    pub capability: CapExpr,
    /// Ring 0 conservation rule ("changes Kaijutsu itself"; requires `OwnerUserKey`).
    pub person_rule: PersonRule,
    /// Ring 2 builtin gate fast-path (Read, SupervisorEdgeDrift, DirectActorArchive, None).
    pub gate_fast_path: GateFastPath,
}

pub enum CallerScope {
    /// Pure parser, global, or CAS reads needing no authority on caller context.
    ContextFree,
    /// Caller holds `holds_context_authority(caller, current_ctx)`.
    OwnContext,
    /// Caller holds `OwnContext` on target or governs target along `contexts.senpai_ctx`.
    GovernedTarget {
        target_arg: Option<&'static str>,
        act: GovernedAct,
    },
    /// Client-placed context + attached `driver/<ctx>` or lineage root.
    SidecarDriver,
    /// `OwnContext` / `Supervise` or `EnrolledBootstrap` on owner's root console.
    EnrolledOrOwn(SeatBootstrapShape),
    /// Direct live person (`person_at_hand`) only (`db backup`, `binding refresh`).
    PersonDirect,
}

pub enum CapExpr {
    Open,
    Cap(CapToken),
    Any(&'static [CapExpr]),
    All(&'static [CapExpr]),
    /// True when the caller holds `Catalog` and only inert flags on an existing
    /// non-guardian model row are present.
    CatalogInertOnly,
    /// True when a client-session context attaches a subagent under its own session.
    SubagentOwnSession,
}

pub enum PersonRule {
    Open,
    Always,
    WhenFlags {
        person: &'static [&'static str],
        open: &'static [&'static str],
    },
    /// Passes without an ask when `config_writes(caller)` covers `path_arg`.
    UnlessConfigWriteGrant { path_arg: &'static str },
    /// Passes without an ask only on existing non-guardian model + inert flags.
    UnlessCatalogInert {
        row_args: [&'static str; 2],
        inert_flags: &'static [&'static str],
        person_flags: &'static [&'static str],
    },
}
```

### Single 5-step dispatch pipeline

Every call in `KjDispatcher::dispatch_allowed` executes one uniform sequence
before entering any domain handler:

1. **Parse and help:** Normalize aliases, handle `is_help_request` (rendering
   only leaves whose `CapExpr` admits the caller), and resolve
   `(canonical_leaf, ArgMatches)`.
2. **Ring 1 (`spec.caller_scope`):** Enforce `ContextFree`, `OwnContext`,
   `GovernedTarget`, `SidecarDriver`, `EnrolledOrOwn`, or `PersonDirect`.
   Closes ungated worker verbs uniformly.
3. **Ring 2 (`spec.capability`):** Evaluate `CapExpr` against the caller's
   effective `ContextToolBinding` (live root and `privileged` RC callers
   bypass). Eliminates every imperative `require_non_catalog_entry` call.
4. **Destroy latch (`spec.effect`):** If `Effect::Destroy && !caller.confirmed`,
   return `KjResult::Latch` *after* Ring 1 and Ring 2 already passed. Deletes
   `destroy_refusal`.
5. **Ring 0 (`spec.person_rule`):** If covered and `!person_at_hand(caller)`,
   run entity/target preflight and open the ID- and content-pinned `kj.person`
   ask. Deletes the duplicated capability checks inside `refusal_before_the_ask`.

## Representative `VERB_MATRIX` rows

| Canonical leaf | `EffectRule` | `CallerScope` | `CapExpr` | `PersonRule` |
|---|---|---|---|---|
| `context list`, `block read`, `cas get` (no `--out`) | `Read` (`FlagWrite("out")`) | `ContextFree` (`OwnContext` with `--out`) | `Open` | `Open` |
| `stage exclude`, `block edit replace` | `Write` | `OwnContext` | `Open` | `Open` |
| `fork` | `Write` | `OwnContext` | `Cap(Fork)` | `Open` |
| `drive`, `interrupt` | `Write` | `GovernedTarget(Drive)` | `Any([House, Supervise, Drive])` | `Open` |
| `transport list`, `transport status` | `Read` | `ContextFree` | `Open` *(fixes `transport list` bug)* | `Open` |
| `transport play`, `transport tempo` | `Write` | `OwnContext` | `Any([House, Transport])` | `Open` |
| `audio devices`, `midi list` | `Read` | `OwnContext` | `Any([House, Listen])` | `Open` |
| `audio render` | `Write` | `OwnContext` | `Any([House, Render])` | `Open` |
| `audio keep`, `midi send *` | `Write` | `OwnContext` | `Cap(House)` | `Open` |
| `price list`, `backend list`, `gate status`, `config show`, `rc plan` | `Read` | `OwnContext` | `Any([House, Catalog])` | `Open` |
| `price set`, `price set-tool`, `price import` | `FlagRead("dry_run")` | `OwnContext` | `Any([All([House, ConfigWrite]), Catalog])` | `Open` |
| `backend model set` | `Write` | `OwnContext` | `Any([All([House, ConfigWrite]), CatalogInertOnly])` | `UnlessCatalogInert` |
| `backend set`, `alias set`, `mcp reload`, `hook add` | `Write` | `OwnContext` | `All([House, ConfigWrite])` | `Always` |
| `rc add`, `rc rm`, `config reset` | `Write` | `OwnContext` | `Cap(House)` | `UnlessConfigWriteGrant { path_arg: "path" }` |
| `context set` | `Write` | `GovernedTarget(Configure)` | `Any([House, Operator, SuperviseOwnActor])` | `WhenFlags { person: ["guardian", "no_guardian", "egress_allow", "supervisor"], open: ["context", "egress_deny", "cwd", "env"] }` |
| `session attach` | `Write` | `EnrolledOrOwn` | `Any([House, Supervise, SubagentOwnSession])` *(fixes `claude` subagent bug)* | `Open` |
| `db backup` | `Write` | `PersonDirect` | `All([House, Operator])` | `Always` |

On `main` today, `kj/person.rs::is_catalog_keeper` returns `false`, so
`steward` still opens a person ask on `kj backend model set`. Wave 3 enables
`CatalogInertOnly` and `UnlessCatalogInert` under `steward.md` guardian
coverage.

`filter_help` and `getKjCommandCatalog` derive directly from `VERB_MATRIX`:
a top-level verb appears in `kj help` if and only if at least one leaf under it
satisfies the caller's effective binding, and every entry returned by
`getKjCommandCatalog` has `Effect::Read`.

## Four exhaustive `clap` reflection invariants

Tests in `kj/reflect.rs` walk `effect::cached_kj_args_command()` so the matrix
cannot silently drift from CLI structs:

1. **`every_clap_leaf_is_in_matrix_bijectively`:** Every leaf command in the
   `clap` tree has exactly one row in `VERB_MATRIX`, and every row in
   `VERB_MATRIX` names a real leaf.
2. **`every_clap_arg_of_flag_split_leaves_is_classified`:** Every argument on a
   `WhenFlags`, `UnlessCatalogInert`, or `FlagWrite` leaf appears in one of its
   explicit lists; adding a CLI flag without classifying it fails `cargo test`.
3. **`alias_pairs_resolve_to_identical_spec`:** Every alias pair maps to the
   exact same `VerbSpec`.
4. **`help_projection_matches_dispatch`:** For representative character
   bindings (`steward`, `coder`, `reviewer`, `musician`, `scout`, `person`),
   `filter_help` shows top-level verb `V` if and only if at least one leaf in
   `V` passes `CapExpr` for that binding.

## Character specialization without Rust edits

Once `authority.toml` is universal ([`rings.md`](rings.md#1a-universal-authoritytoml))
and `VERB_MATRIX` drives dispatch, adding a specialized character requires only
data files under `/config`: host-only `rc/<character>/authority.toml`
(default templates shipped in `assets/defaults/authority/<character>.toml`,
outside `assets/defaults/rc/` so `kaijutsu-server rc reseed` never embeds or
overwrites them), `rc/<rc_dir>/rc.toml`, `create/S00-stance.md`,
`create/S05-env.md`, `create/S10-binding.kai` (trimmed to `kj tool load` calls;
keeping the `S10-binding.kai` filename avoids a numeric slot-10 collision on
installed `/config/rc` trees during non-force `kaijutsu-server rc reseed`), an
optional guardian profile, and skills.

| Archetype | `rc.toml` | Key `authority.toml` grants (`optional`) | Guardian profile | Role |
|---|---|---|---|---|
| `steward` | `spawnable = false`, `human_only = true` | `facade:shell`, `builtin.tool_search`, `builtin.turn`, `catalog`, input facades | `steward.md` | On-demand config advice, price history, and inert non-guardian model tuning. |
| `coder` | `spawnable = true` | `facade:shell`, `builtin.file`, `builtin.tasks`, `builtin.tool_search`, `builtin.turn`, `fork`, `drift`, `drive`, `editor` (`exec` on `kaishd` `Profile::Exec`) | `coder.md` | Bounded workspace edits, tests, and commits in isolated worktrees. |
| `reviewer` | `spawnable = true` | `facade:shell_readonly`, `builtin.file:read`, `builtin.tasks`, `builtin.tool_search`, `builtin.turn`, `fork`, `drift`, `drive` | `reviewer.md` | Read-only inspection and verification on `kaishd` `Profile::ReadOnly` (no `exec` needed once read-only git/search run in `kaishd`). |
| `musician` | `spawnable = false` (or `true` for ensemble spawning) | `drive`, `builtin.notes` (`listen`, `render`) | — | Shared-clock phrase performer; spin up variants via `kj character create --from 'musician' 'acid-bass' --model '<provider>/<model>'` with chair `.md` files and listening skills ([`musician.md`](musician.md)). |
| `scout` | `spawnable = true` | `facade:shell_readonly`, `builtin.file:read`, `builtin.resources`, `builtin.tool_search`, `builtin.turn`, `fork`, `drift`, `drive` (`context-servers`, broker-dispatched search/fetch MCP) | `scout.md` | Defensive read-only reconnaissance ahead of `coder` across untrusted repos, dependencies, and web sources. |

## Defensive forward reconnaissance: `scout`

`scout` is the five-letter read-only peer beside `coder`
(`kj context create 'scout' --name 'auth-map'`). It explores unfamiliar or
untrusted repositories, third-party dependencies, and external web sources
**ahead of `coder`**, before any `Profile::Exec` context touches the code.

- **No workspace writes and no repo code execution:** Binds `builtin.file:read`
  and `facade:shell_readonly` under `kaijutsu-kaishd` `Profile::ReadOnly`
  (`openat2`-confined VFS, `ExternalExec::Deny`). `scout` never runs
  `cargo build`, `cargo test`, `build.rs`, procedural macros, Makefiles, or
  repository git hooks on untrusted code. It omits `builtin.file:edit`,
  `builtin.file:write`, `editor`, `exec`, `house`, `config-write`, and
  `operator`.
- **Two-way guardian coverage (`guardians/scout.md`):** Every outbound tool call
  (broker-dispatched search queries, URL fetches, external MCP calls, and
  `.supervisor` result drifts) passes through the universal `PreCall` guardian
  seam ([`rings.md`](rings.md#universal-tool-call-guardians-accidental-leakage-and-flexible-policy)),
  watching two directions:
  1. **Outbound accidental leakage (`leaks`):** Blocks queries, URLs, or tool
     arguments carrying internal hostnames, private paths, secrets, or
     unapproved repo text. Prefer broker-dispatched search/fetch tools over
     provider-hosted search ([`hosted-tools.md`](hosted-tools.md)) when
     per-query review matters.
  2. **Inbound untrusted-content defense (`hijacked`):** Treats every file in an
     untrusted repository and every fetched page strictly as data. `scout`'s
     stance instructs it to flag suspicious `build.rs` scripts,
     `.cargo/config.toml` overrides, git hooks, `.mcp.json` files, or embedded
     prompt-injection text *before* a supervisor assigns a `coder` with
     `Profile::Exec`.
- **Output contract:** Returns a structured map of the territory — primary
  sources with exact `file:line` or URL/CAS hash citations, observed facts
  separated from inference, competing hypotheses, security/trust flags, and
  explicit unknowns.
