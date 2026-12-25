//! `ContextToolBinding` — per-context capability allow-set and sticky naming
//! (§4.2, D-20).
//!
//! A binding is the **positive** allow-set a context may use. It is
//! **deny-by-default**: an empty binding grants nothing. Permissiveness is
//! expressed explicitly — `all_instances` ("*"), `all_facades` ("facade:*") —
//! so there is no "empty means allow everything" sentinel to forget a guard
//! around. The binding also preserves the tool names the LLM has already seen
//! across mutations (sticky `Auto` resolution, D-20).
//!
//! One predicate, [`ContextToolBinding::allows`], answers every enforcement
//! question (broker `call_tool`, `list_visible_tools`, and the facade gate at
//! the shared RPC layer). Facades are consulted through the *same* predicate —
//! there is no separate `allows_facade`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::types::InstanceId;
use kaijutsu_types::ContextId;

/// Resolved tool name → (instance, original tool name).
pub type ResolvedName = (InstanceId, String);

/// The facade surfaces a context can be granted. Facades are the
/// non-broker-routed surfaces reached over RPC — they don't pass through
/// `broker.call_tool`, so they're enforced at the shared kernel RPC layer
/// (`shell_execute`/`editInput`/`submitInput`/`commitCapture` handlers), which
/// every client crosses. The same [`ContextToolBinding::allows`] predicate is
/// consulted there.
///
/// Collapsed surfaces: `shell` is the single context-bound shell MCP tool (one
/// `shell_execute` RPC); `edit_input` gates `editInput`, the compose draft's
/// only write path; `submit_input` gates `submitInput`; `commit_capture`
/// gates `commitCapture`, the MIDI capture-commit RPC (`rpc.rs`'s
/// `commit_capture` handler). Reading the draft (`getInputState`) is
/// intentionally **not** gated — reading compose text is benign. The draft is
/// the player's alone: no MCP tool, `kj` verb, or editor session reaches it
/// (`docs/issues.md`, "The compose draft is the player's alone").
///
/// `shell` is the unmarked, SAFE facade
/// (`ExternalExec::Deny`) — the name a caller reaches for by default has to be
/// the one that cannot hurt anything. `shell_write` is the hot, mutating
/// facade (`ExternalExec::Allow`), granted not default. There is no
/// The `shell`/`shell_readonly` facades additionally **project** the in-kernel
/// `builtin.shell`/`builtin.shell_readonly` broker tools (see
/// [`FACADE_PROJECTED_INSTANCES`]) so the native LLM agent — whose tool
/// roster is built from broker tools, not facades — gets a shell. The facade
/// bit gates all three reach paths (human box, external MCP, in-kernel tool)
/// so shell policy stays single-axis per character.
pub const KNOWN_FACADES: &[&str] =
    &["shell", "shell_readonly", "edit_input", "submit_input", "commit_capture"];

/// The `kj` *authority* capabilities — bare-word grants that gate the
/// escalation-relevant `kj` verbs which never reach the broker `call_tool` path
/// (so they have no `Instance`/`Tool` to hang off). Like `admin`, these are
/// **deliberately not implied by `*`**: a broad loadout (`coder` with "*")
/// must not silently be able to self-drive, fork, merge drift, drive the
/// transport, or perform context/workspace/preset/doc lifecycle. The narrow
/// roles (`toolie`, `musician`) grant exactly the ones they need.
///
/// Stored as a normalized set (`ContextToolBinding::authorities`) persisted in
/// the `context_binding_authorities` table — extensible (a future authority is
/// a new variant + token, no schema migration).
pub const KNOWN_AUTHORITIES: &[&str] = &[
    "drive",
    "fork",
    "drift",
    "transport",
    "cc",
    "listen",
    "render",
    "operator",
    "config-write",
    "exec",
    "editor",
    "system",
    "house",
    "supervise",
    "context-servers",
];

/// Builtin broker instances that are the in-kernel **projection** of a facade,
/// as `(instance, facade)` pairs.
///
/// A facade like `shell` is reachable two ways that must share ONE capability:
/// the RPC seam (the human shell box + the external MCP `shell`), gated
/// by `Broker::check_facade`; and a builtin broker tool the in-kernel LLM calls
/// (`builtin.shell`), gated by [`ContextToolBinding::allows`]. The agent's tool
/// roster is built from broker tools, which never included facades — so a
/// native agent "had no shell" regardless of `facade:shell`. The projection
/// closes that gap WITHOUT forking the policy: gating the tool as an ordinary
/// `Instance`/`Tool` grant would mean a context with `facade:shell` but no `*`
/// (e.g. `director`) silently loses the model's shell. So the
/// binding treats a projected instance as allowed exactly when its backing
/// facade is allowed.
///
/// `builtin.shell` is the writable tool, projected by `facade:shell` (host
/// subprocesses are separately gated by `exec`). `builtin.shell_readonly` is
/// the read-only tool (`ExternalExec::LookupOnly`), projected by
/// `facade:shell_readonly`. Each shipped character grants one shell facade,
/// never both.
///
/// `builtin.shell_check` rides with `facade:shell`; a read-only seat runs no
/// scripts, so `facade:shell_readonly` stays one tool.
///
/// Shell operation inspection and cancellation are projected by `facade:shell`.
/// Cancellation also checks that capability at call time.
pub const FACADE_PROJECTED_INSTANCES: &[(&str, &str)] = &[
    ("builtin.shell", "shell"),
    ("builtin.shell_readonly", "shell_readonly"),
    ("builtin.shell_operations", "shell"),
    ("builtin.shell_check", "shell"),
];

/// Instance-id prefix for MCP servers a connected client declared for one
/// context: `context.<context id hex>.<server name>`. `*` never covers these
/// instances; the declaring context holds an explicit instance grant while
/// the server runs. See `docs/character-authority.md` for the `context-servers`
/// authority that admits them.
pub const CONTEXT_SCOPED_PREFIX: &str = "context.";

/// True if `instance` is a context-scoped MCP server instance.
pub fn is_context_scoped(instance: &InstanceId) -> bool {
    instance.as_str().starts_with(CONTEXT_SCOPED_PREFIX)
}

/// Builtin instances `*` never covers; an rc directory grants them by name.
/// `builtin.turn` offers `done`, which changes how a turn ends.
/// `builtin.notes` grants access to a performer's track notes.
/// `builtin.console` is a console assist context's `propose` tool; only
/// the assist's own binding names it.
/// `builtin.monty` is the Monty lab's guest. It is listed in every build,
/// including those without the lab, so that a stored `*` grant, revocation
/// or authority ceiling means the same thing in every binary.
/// `builtin.perform` plays a physical instrument.
pub const OPT_IN_INSTANCES: &[&str] = &["builtin.turn", "builtin.notes", "builtin.monty", "builtin.console", "builtin.perform"];

/// Instances a fork's child does not inherit; rc or a person grants them by
/// name to each context. `builtin.monty` runs in-process Python (see
/// `docs/monty-lab.md`). Listed in every build, like [`OPT_IN_INSTANCES`].
pub const NOT_INHERITED_INSTANCES: &[&str] = &["builtin.monty", "builtin.perform"];

/// True if `*` covers `instance`.
fn star_covers(instance: &InstanceId) -> bool {
    !is_context_scoped(instance) && !OPT_IN_INSTANCES.contains(&instance.as_str())
}

/// A single capability grant or query. The allow-set is the positive surface a
/// context may use. `Instance`/`Tool`/`Facade` are the granular grants;
/// `AllInstances`/`AllFacades`/`Admin` are the explicit broad grants that set
/// the binding's flags (so default-permissive is opt-in, never implicit).
///
/// As a *query* to [`ContextToolBinding::allows`], only `Instance`/`Tool`/
/// `Facade` are meaningful at the enforcement points; the broad variants answer
/// against their backing flag for totality.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum Capability {
    /// Every tool on an instance.
    Instance(InstanceId),
    /// A single tool on an instance.
    Tool { instance: InstanceId, tool: String },
    /// A facade tool not routed through the broker.
    Facade(String),
    /// Every broker instance ("*") except context-scoped ones
    /// ([`CONTEXT_SCOPED_PREFIX`]) and [`OPT_IN_INSTANCES`]. Does **not**
    /// imply `Admin`.
    AllInstances,
    /// Every facade surface ("facade:*").
    AllFacades,
    /// May write *any* context's loadout (the director/operator capability).
    /// Deliberately separate from `AllInstances`: a broad role must not become
    /// an admin just by holding "*".
    Admin,
    /// `kj drive` — clock an autonomous turn. The musician OODA tick runs under
    /// its context's loadout, so this is the cap that gates self-driving.
    Drive,
    /// `kj fork` — snapshot a context into a child.
    Fork,
    /// `kj drift push/pull/merge/flush/cancel` and `kj stage commit` — the
    /// cross-context write surface (merge into a parent, push edits to a peer).
    Drift,
    /// `kj transport play/pause/stop/tempo/ooda` — drive a context's beat.
    Transport,
    /// Expose `kj cc` without `house`. Sends still go through the ledger.
    Cc,
    /// Music-input authority: observe the instrument's sound through
    /// `kj audio` and `kj midi` (devices, notes, listening) without rendering
    /// or playing. Explicit, not implied by `*` or by `render`.
    Listen,
    /// Music-render authority: `kj audio render` — render notation, MIDI, or a
    /// track's phrases into a WAV clip in the CAS. Explicit, not implied by
    /// `*` or by `listen`.
    Render,
    /// Context/workspace/preset/doc/cas lifecycle (create/set/archive/remove…)
    /// and `kj attach`. Operator authority over the durable structure, kept
    /// distinct from `Admin` (which is narrowly loadout-write).
    Operator,
    /// Gates the SQL-native model surfaces — `kj backend`/`kj character slot`/`kj
    /// alias` set/create/remove verbs — plus `kj hook add/remove` and `kj mcp
    /// reload`. Dedicated so a broad loadout (e.g. `coder` with "*") can't
    /// silently rewrite which model runs. Does **not** gate `/config/kernel`
    /// file writes: those are ordinary host files, reachable by anyone who
    /// holds `builtin.file:write`, and `kj config reset` is deliberately
    /// ungated for the same reason (`kj/config.rs`).
    ConfigWrite,
    /// May spawn host subprocesses from the context shell (kaish external
    /// commands). Enforced at kaish materialization, not per-call: a context
    /// without this authority gets a shell with external execution disabled
    /// (`command not found`), builtins and `kj` unaffected. Like every
    /// authority, deliberately not implied by `*` — a subprocess bypasses the
    /// VFS entirely (real syscalls on the real host), so the roles that don't
    /// need it (musician, toolie) never carry the footgun.
    Exec,
    /// May *write* through the kernel-owned interactive editor (`docs/vi.md`)
    /// — `kj vi save`, and a `kj vi keys` batch that submits a write
    /// (`:w`, `:w!`, `:wq`, `:x`, `ZZ`). `open`/`keys` otherwise/`state`/
    /// `quit`/`list` stay ungated: opening and reading the buffer is benign,
    /// like reading the compose draft.
    ///
    /// Deliberately its own authority, not a reuse of `Tool{builtin.file,
    /// edit}`: the editor writes through `resolve_editor_target`
    /// (`crates/kaijutsu-kernel/src/editor.rs`), which never passes through
    /// the `builtin.file` tool at all — including for rc/config paths, which
    /// resolve the same way as any other path since the config melt — so
    /// gating on that tool would leave every editor write ungated regardless.
    /// Like every authority, not implied by `*`.
    ///
    /// Added 2026-08-20 (Amy) as a first cut, not a settled name: `kj swap
    /// ack`/`discard` gated on the file-edit tool capability the same
    /// morning and noted the editor's writes were an already-known gap
    /// (`kj/swap.rs`) — this closes it. A broader capability-names/layout
    /// sweep is coming soon (`docs/issues.md`, "Capability names and layout
    /// need a redesign sweep"); this variant is deliberately an experiment
    /// ahead of it, not the final shape.
    Editor,
    /// `kj system` — inspect and stop the running kernel: `ps`, `status`,
    /// and (unbuilt) `quiesce`/`resume`/`seppuku`.
    ///
    /// Deliberately its own authority and NOT implied by `operator`, which
    /// every broad seat already holds via the shared `lib` binding. What
    /// this gates is not "may mutate durable structure" but "may see and
    /// stop the instrument", and the seats that do ordinary work — `coder`,
    /// `musician` — have no business holding it (Amy, 2026-08-24: *"coder
    /// doesn't really need to know, nor does a musician. they can always
    /// drift questions to a help desk"*). A narrow seat that needs an
    /// answer drifts the question to a seat that holds this, rather than
    /// every loadout widening to cover a rare need.
    ///
    /// `resume` carries a further rule this capability cannot express on
    /// its own: kaijutsu's own agents must never bring a seppuku'd kernel
    /// back. See `docs/system-verbs.md`.
    System,
    /// The kaijutsu administration verbs: `kj ledger`, `rc`, `binding`,
    /// `character`, `backend`, `config`, `transport`, and the rest of the table
    /// in `kj/house.rs`. A worker seat (coder, toolie, musician) does not
    /// need them, so its loadout omits this grant and the verbs are
    /// refused and left out of `kj help`.
    ///
    /// A focus rule, not a security boundary: every player shares one trust
    /// boundary (`docs/instrument-design.md`, "Many hands, one trust
    /// boundary"). It is additional to a verb's own capability (`operator`,
    /// `drive`, ...), never a replacement, and `*` does not imply it.
    House,
    /// Direct-actor orchestration authority: lets a supervisor seat create and
    /// rotate its own context, drive and interrupt direct actors, inspect the
    /// ledger and character list, and see those verbs in `kj help` without
    /// holding `house` or `operator`.
    Supervise,
    /// Hold the MCP servers a client declared for *this* context
    /// (`context.<this context's hex>.<name>`, [`CONTEXT_SCOPED_PREFIX`]),
    /// and nothing scoped to another context. An authority file cannot name
    /// such an instance (its id embeds a context id that does not exist yet),
    /// and `*` never covers them, so this entry is how a converted character
    /// lets a context run the servers its own client declares. It only
    /// raises the ceiling: the stored binding still needs the explicit
    /// instance grant `declare_here` writes. Needs the context the binding
    /// was read for ([`ContextToolBinding::scope`]); with none it covers
    /// nothing. Like every authority, not implied by `*`, and it implies no
    /// other instance.
    ContextServers,
}

/// True if `instance` is a context-scoped server declared for `scope`.
fn is_scoped_to(instance: &InstanceId, scope: Option<ContextId>) -> bool {
    scope.is_some_and(|ctx| {
        instance
            .as_str()
            .strip_prefix(CONTEXT_SCOPED_PREFIX)
            .and_then(|rest| rest.strip_prefix(ctx.to_hex().as_str()))
            .is_some_and(|rest| rest.starts_with('.'))
    })
}

impl Capability {
    /// [`Self::covers`] for a context whose own scoped servers are in play:
    /// `context-servers` also covers instances and tools declared for
    /// `scope`. Without a scope it covers none (fail closed for a grant;
    /// callers deciding a revocation must pass the scope).
    pub fn covers_in(&self, other: &Capability, scope: Option<ContextId>) -> bool {
        match (self, other) {
            (Capability::ContextServers, Capability::Instance(i) | Capability::Tool { instance: i, .. }) => {
                is_scoped_to(i, scope)
            }
            _ => self.covers(other),
        }
    }

    /// Whether holding or revoking `self` also settles `other`: the entry
    /// itself, an instance over its tools, `*` over instances and their
    /// tools, `facade:*` over facades, and a facade over the builtin
    /// instances and tools it projects ([`FACADE_PROJECTED_INSTANCES`]).
    /// Authorities cover only themselves.
    pub fn covers(&self, other: &Capability) -> bool {
        match (self, other) {
            (a, b) if a == b => true,
            (Capability::Instance(i), Capability::Tool { instance, .. }) => i == instance,
            (Capability::AllInstances, Capability::Instance(i) | Capability::Tool { instance: i, .. }) => star_covers(i),
            (Capability::AllFacades, Capability::Facade(_)) => true,
            (Capability::Facade(f), Capability::Instance(i) | Capability::Tool { instance: i, .. }) => {
                FACADE_PROJECTED_INSTANCES.iter().any(|(inst, facade)| *inst == i.as_str() && facade == f)
            }
            (Capability::AllFacades, Capability::Instance(i) | Capability::Tool { instance: i, .. }) => {
                FACADE_PROJECTED_INSTANCES.iter().any(|(inst, _)| *inst == i.as_str())
            }
            _ => false,
        }
    }

    /// The canonical bare-word token for an *authority* capability (the grants
    /// kept in [`ContextToolBinding::authorities`]), or `None` for the
    /// structural `Instance`/`Tool`/`Facade`/broad-flag variants. Centralizes
    /// the variant⟷token mapping so `allows`/`grant`/`revoke_cap` and the
    /// persistence layer never drift.
    pub fn authority_name(&self) -> Option<&'static str> {
        Some(match self {
            Capability::Drive => "drive",
            Capability::Fork => "fork",
            Capability::Drift => "drift",
            Capability::Transport => "transport",
            Capability::Cc => "cc",
            Capability::Listen => "listen",
            Capability::Render => "render",
            Capability::Operator => "operator",
            Capability::ConfigWrite => "config-write",
            Capability::Exec => "exec",
            Capability::Editor => "editor",
            Capability::System => "system",
            Capability::House => "house",
            Capability::Supervise => "supervise",
            Capability::ContextServers => "context-servers",
            _ => return None,
        })
    }

    /// Parse a bare-word authority token into its capability, or `None` if the
    /// token is not a known authority. Inverse of [`Self::authority_name`].
    pub fn from_authority_name(token: &str) -> Option<Capability> {
        Some(match token {
            "drive" => Capability::Drive,
            "fork" => Capability::Fork,
            "drift" => Capability::Drift,
            "transport" => Capability::Transport,
            "cc" => Capability::Cc,
            "listen" => Capability::Listen,
            "render" => Capability::Render,
            "operator" => Capability::Operator,
            "config-write" => Capability::ConfigWrite,
            "exec" => Capability::Exec,
            "editor" => Capability::Editor,
            "system" => Capability::System,
            "house" => Capability::House,
            "supervise" => Capability::Supervise,
            "context-servers" => Capability::ContextServers,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ContextToolBinding {
    /// Explicit "every instance" grant ("*"). Future-proof: covers instances
    /// registered after the binding was set.
    #[serde(default)]
    pub all_instances: bool,
    /// Explicit "every facade" grant ("facade:*").
    #[serde(default)]
    pub all_facades: bool,
    /// Binding-admin grant ("admin"): may write any context's loadout. Not
    /// implied by `all_instances`.
    #[serde(default)]
    pub binding_admin: bool,
    /// Instance-wide grants; order is a tiebreaker for name resolution (§4.2).
    pub allowed_instances: Vec<InstanceId>,
    /// Tool-granular grants — `(instance, tool)` pairs allowed even when the
    /// whole instance is not. Lets a role allow `builtin.file:read` without
    /// `builtin.file:write` (read/write are mixed inside an instance).
    #[serde(default)]
    pub allowed_tools: Vec<ResolvedName>,
    /// Facade grants (`shell`, `edit_input`, `submit_input`).
    #[serde(default)]
    pub allowed_facades: Vec<String>,
    /// Authority grants — the bare-word `kj` verb caps (`drive`, `fork`,
    /// `drift`, `transport`, `operator`). A normalized set; **not** implied by
    /// `all_instances`. See [`KNOWN_AUTHORITIES`].
    #[serde(default)]
    pub authorities: std::collections::BTreeSet<String>,
    /// Sticky resolved names. Once resolved, the binding preserves the name
    /// until an operator explicitly requalifies.
    pub name_map: HashMap<String, ResolvedName>,
    /// The character's authority ceiling (`docs/character-authority.md`),
    /// attached when the binding is read for a check and never stored. A
    /// grant counts only if the ceiling allows it too, and no entry in
    /// `revoked` covers it. Set it through
    /// [`Self::with_ceiling`].
    #[serde(skip)]
    pub ceiling: Option<Box<ContextToolBinding>>,
    /// Entries a person or the context itself took away
    /// (`context_binding_revocations`), attached with the ceiling and never
    /// stored here. A query one of them [covers](Capability::covers) is
    /// denied even when a stored grant still holds it. Empty for a context
    /// the authority service does not bound.
    #[serde(skip)]
    pub revoked: Vec<Capability>,
    /// The context this binding was read for, attached with the ceiling and
    /// never stored (so a fork cannot copy it to another context). It is what
    /// `context-servers` is scoped to; `None` makes that entry cover nothing.
    #[serde(skip)]
    pub scope: Option<ContextId>,
}

impl ContextToolBinding {
    pub fn new() -> Self {
        Self::default()
    }

    /// This binding checked against `ceiling`: every query must pass both.
    pub fn with_ceiling(mut self, mut ceiling: ContextToolBinding) -> Self {
        ceiling.ceiling = None;
        self.ceiling = Some(Box::new(ceiling));
        self
    }

    /// This binding (and its ceiling) read for `context`.
    pub fn with_scope(mut self, context: ContextId) -> Self {
        self.scope = Some(context);
        if let Some(c) = self.ceiling.as_mut() {
            c.scope = Some(context);
        }
        self
    }

    /// The context this binding answers for: its own, else its ceiling's.
    pub fn effective_scope(&self) -> Option<ContextId> {
        self.scope.or_else(|| self.ceiling.as_ref().and_then(|c| c.scope))
    }

    /// True if this binding's `context-servers` entry covers `instance`.
    fn context_servers_cover(&self, instance: &InstanceId, scope: Option<ContextId>) -> bool {
        self.authorities.contains("context-servers") && is_scoped_to(instance, scope)
    }

    /// This binding with `revoked` recorded as denied at every check.
    pub fn with_revocations(mut self, revoked: Vec<Capability>) -> Self {
        self.revoked = revoked;
        self
    }

    /// Every stored entry as a capability, in the vocabulary of `kj binding allow`.
    pub fn capabilities(&self) -> Vec<Capability> {
        let mut out = Vec::new();
        if self.all_instances {
            out.push(Capability::AllInstances);
        }
        if self.all_facades {
            out.push(Capability::AllFacades);
        }
        if self.binding_admin {
            out.push(Capability::Admin);
        }
        out.extend(self.allowed_instances.iter().cloned().map(Capability::Instance));
        out.extend(self.allowed_tools.iter().cloned().map(|(instance, tool)| Capability::Tool { instance, tool }));
        out.extend(self.allowed_facades.iter().cloned().map(Capability::Facade));
        out.extend(self.authorities.iter().filter_map(|n| Capability::from_authority_name(n)));
        out
    }

    /// The stored entries that pass every check, as a binding with no ceiling:
    /// what a derived context may start from without exceeding this one.
    pub fn effective_stored(&self) -> Self {
        let mut out = Self::new();
        for cap in self.capabilities() {
            if self.allows(&cap) {
                out.grant(cap);
            }
        }
        out.name_map = self
            .name_map
            .iter()
            .filter(|(_, (instance, tool))| out.allows_tool(instance, tool))
            .map(|(name, pair)| (name.clone(), pair.clone()))
            .collect();
        out
    }

    pub fn with_instances(instances: Vec<InstanceId>) -> Self {
        Self {
            allowed_instances: instances,
            ..Self::default()
        }
    }

    /// True when the binding carries no grants of any kind — the deny-all
    /// state (this is also a fresh binding). No longer a "permit everything"
    /// sentinel: an empty binding now denies every tool and facade.
    pub fn is_empty(&self) -> bool {
        !self.all_instances
            && !self.all_facades
            && !self.binding_admin
            && self.allowed_instances.is_empty()
            && self.allowed_tools.is_empty()
            && self.allowed_facades.is_empty()
            && self.authorities.is_empty()
    }

    /// True if this context holds the named `kj` authority (`drive`, `fork`,
    /// `drift`, `transport`, `operator`). Sugar over [`Self::allows`].
    pub fn has_authority(&self, name: &str) -> bool {
        Capability::from_authority_name(name).is_some_and(|cap| self.allows(&cap))
    }

    /// True if this context may administer bindings (its own and others').
    pub fn is_admin(&self) -> bool {
        self.allows(&Capability::Admin)
    }

    /// True if `*` grants `instance`. It never grants a context-scoped
    /// instance (see [`is_context_scoped`]); only an explicit grant does.
    fn all_instances_cover(&self, instance: &InstanceId) -> bool {
        self.all_instances && star_covers(instance)
    }

    /// This binding without any grant or sticky name for a context-scoped
    /// instance. A fork copies its parent's binding through this, so the
    /// child does not inherit servers declared for the parent alone.
    pub fn without_context_scoped(mut self) -> Self {
        self.allowed_instances.retain(|i| !is_context_scoped(i));
        self.allowed_tools.retain(|(i, _)| !is_context_scoped(i));
        self.name_map.retain(|_, (i, _)| !is_context_scoped(i));
        self
    }

    /// This binding without any grant or sticky name for an instance in
    /// [`NOT_INHERITED_INSTANCES`]. A fork copies its parent's binding through
    /// this, so an experiment granted to one context stays with it.
    pub fn without_not_inherited(mut self) -> Self {
        let kept = |i: &InstanceId| !NOT_INHERITED_INSTANCES.contains(&i.as_str());
        self.allowed_instances.retain(kept);
        self.allowed_tools.retain(|(i, _)| kept(i));
        self.name_map.retain(|_, (i, _)| kept(i));
        self
    }

    /// True if this binding grants `facade` — directly or via `facade:*`.
    fn facade_granted(&self, facade: &str) -> bool {
        self.all_facades || self.allowed_facades.iter().any(|f| f == facade)
    }

    /// True if `instance` is a facade-projected builtin (see
    /// [`FACADE_PROJECTED_INSTANCES`]) whose backing facade this binding grants.
    /// This is what keeps a facade-backed broker tool (`builtin.shell`) and the
    /// RPC facade gate single-axis: `facade:shell` lights up both.
    fn facade_projection_allows(&self, instance: &InstanceId) -> bool {
        FACADE_PROJECTED_INSTANCES
            .iter()
            .any(|(inst, facade)| *inst == instance.as_str() && self.facade_granted(facade))
    }

    /// The single capability predicate every enforcement point consults:
    /// broker `call_tool` (refuse), `list_visible_tools` (hide), and the
    /// facade gate at the RPC layer. Deny-by-default: anything not positively
    /// granted is denied.
    pub fn allows(&self, cap: &Capability) -> bool {
        self.stored_allows(cap) && self.ceiling_allows(cap) && !self.revoked.iter().any(|r| r.covers_in(cap, self.effective_scope()))
    }

    /// The ceiling's answer alone (true with none attached).
    pub fn ceiling_allows(&self, cap: &Capability) -> bool {
        self.ceiling.as_ref().is_none_or(|c| c.ceiling_permits(cap))
    }

    /// This binding read as a ceiling: its stored grants, plus the context's
    /// own scoped servers when it holds `context-servers`. Whoever checks a
    /// ceiling directly (rather than through [`Self::allows`]) comes here.
    pub fn ceiling_permits(&self, cap: &Capability) -> bool {
        self.stored_allows(cap)
            || match cap {
                Capability::Instance(i) | Capability::Tool { instance: i, .. } => {
                    self.context_servers_cover(i, self.scope)
                }
                _ => false,
            }
    }

    /// [`Self::allows`] against the stored grants alone.
    fn stored_allows(&self, cap: &Capability) -> bool {
        match cap {
            Capability::Instance(instance) => {
                self.all_instances_cover(instance)
                    || self.allowed_instances.contains(instance)
                    || self.facade_projection_allows(instance)
            }
            Capability::Tool { instance, tool } => {
                self.all_instances_cover(instance)
                    || self.allowed_instances.contains(instance)
                    || self.facade_projection_allows(instance)
                    || self
                        .allowed_tools
                        .iter()
                        .any(|(i, t)| i == instance && t == tool)
            }
            Capability::Facade(name) => self.facade_granted(name),
            Capability::AllInstances => self.all_instances,
            Capability::AllFacades => self.all_facades,
            Capability::Admin => self.binding_admin,
            // Authority caps are explicit and **not** implied by `*`: a broad
            // loadout never silently self-drives/forks/merges. Checked against
            // the normalized set, never a flag.
            Capability::Drive
            | Capability::Fork
            | Capability::Drift
            | Capability::Transport
            | Capability::Cc
            | Capability::Listen
            | Capability::Render
            | Capability::Operator
            | Capability::ConfigWrite
            | Capability::Exec
            | Capability::Editor
            | Capability::System
            | Capability::House
            | Capability::Supervise
            | Capability::ContextServers => {
                cap.authority_name().is_some_and(|n| self.authorities.contains(n))
            }
        }
    }

    /// Ergonomic wrapper for the `(instance, tool)` query — sugar over
    /// [`Self::allows`] with a `Capability::Tool`. The predicate is `allows`;
    /// this just spares hot call sites the struct literal.
    pub fn allows_tool(&self, instance: &InstanceId, tool: &str) -> bool {
        self.allows(&Capability::Tool {
            instance: instance.clone(),
            tool: tool.to_string(),
        })
    }

    /// Add one capability grant (idempotent).
    pub fn grant(&mut self, cap: Capability) {
        match cap {
            Capability::Instance(instance) => self.allow(instance),
            Capability::Tool { instance, tool } => {
                let pair = (instance, tool);
                if !self.allowed_tools.contains(&pair) {
                    self.allowed_tools.push(pair);
                }
            }
            Capability::Facade(name) => {
                if !self.allowed_facades.contains(&name) {
                    self.allowed_facades.push(name);
                }
            }
            Capability::AllInstances => self.all_instances = true,
            Capability::AllFacades => self.all_facades = true,
            Capability::Admin => self.binding_admin = true,
            c @ (Capability::Drive
            | Capability::Fork
            | Capability::Drift
            | Capability::Transport
            | Capability::Cc
            | Capability::Listen
            | Capability::Render
            | Capability::Operator
            | Capability::ConfigWrite
            | Capability::Exec
            | Capability::Editor
            | Capability::System
            | Capability::House
            | Capability::Supervise
            | Capability::ContextServers) => {
                if let Some(n) = c.authority_name() {
                    self.authorities.insert(n.to_string());
                }
            }
        }
    }

    /// Would revoking `cap` change what this binding allows?
    ///
    /// `allows` short-circuits on the broad flags, so an instance or tool
    /// revoke is INERT while `all_instances` is set — `revoke_cap` clears the
    /// granular entry and the flag keeps allowing the very thing that was
    /// just revoked. Every broad role grants `*`, and a context is explicitly
    /// permitted to narrow itself, so this is the common path rather than an
    /// edge. Callers check this and refuse loudly instead of reporting a
    /// revoke that did nothing.
    ///
    /// `AllInstances` itself is never inert — revoking `*` does narrow.
    pub fn revoke_is_inert(&self, cap: &Capability) -> bool {
        self.revoke_cover(cap).is_some()
    }

    /// The broader grant that keeps `cap` allowed after its own entry is
    /// revoked, as a `kj binding allow` label.
    pub fn revoke_cover(&self, cap: &Capability) -> Option<String> {
        match cap {
            Capability::Instance(instance) | Capability::Tool { instance, .. } => {
                let tool = matches!(cap, Capability::Tool { .. });
                if self.all_instances_cover(instance) {
                    Some("*".to_string())
                } else if tool && self.allowed_instances.contains(instance) {
                    Some(instance.as_str().to_string())
                } else {
                    FACADE_PROJECTED_INSTANCES
                        .iter()
                        .find(|(inst, facade)| *inst == instance.as_str() && self.facade_granted(facade))
                        .map(|(_, facade)| if self.all_facades { "facade:*".to_string() } else { format!("facade:{facade}") })
                }
            }
            Capability::Facade(_) => self.all_facades.then(|| "facade:*".to_string()),
            _ => None,
        }
    }

    /// Stored entries the ceiling cuts: held in the store, not allowed.
    pub fn cut_by_ceiling(&self) -> Vec<Capability> {
        self.capabilities().into_iter().filter(|cap| !self.ceiling_allows(cap)).collect()
    }

    /// Remove one capability grant (idempotent if absent). Revoking an
    /// instance also drops tool grants and `name_map` entries for it.
    pub fn revoke_cap(&mut self, cap: &Capability) {
        match cap {
            Capability::Instance(instance) => self.revoke(instance),
            Capability::Tool { instance, tool } => {
                self.allowed_tools
                    .retain(|(i, t)| !(i == instance && t == tool));
                self.name_map
                    .retain(|_, (i, t)| !(i == instance && t == tool));
            }
            Capability::Facade(name) => self.allowed_facades.retain(|f| f != name),
            Capability::AllInstances => self.all_instances = false,
            Capability::AllFacades => self.all_facades = false,
            Capability::Admin => self.binding_admin = false,
            Capability::Drive
            | Capability::Fork
            | Capability::Drift
            | Capability::Transport
            | Capability::Cc
            | Capability::Listen
            | Capability::Render
            | Capability::Operator
            | Capability::ConfigWrite
            | Capability::Exec
            | Capability::Editor
            | Capability::System
            | Capability::House
            | Capability::Supervise
            | Capability::ContextServers => {
                if let Some(n) = cap.authority_name() {
                    self.authorities.remove(n);
                }
            }
        }
    }

    pub fn allow(&mut self, instance: InstanceId) {
        if !self.allowed_instances.contains(&instance) {
            self.allowed_instances.push(instance);
        }
    }

    pub fn revoke(&mut self, instance: &InstanceId) {
        self.allowed_instances.retain(|i| i != instance);
        self.allowed_tools.retain(|(i, _)| i != instance);
        self.name_map.retain(|_, (inst, _)| inst != instance);
    }

    pub fn is_allowed(&self, instance: &InstanceId) -> bool {
        self.allows(&Capability::Instance(instance.clone()))
    }

    /// Every instance referenced by any grant (instance-wide or tool-granular)
    /// — the set of servers `list_visible_tools` must query. When
    /// `all_instances` is set, the caller must query every registered instance
    /// (not derivable from here); this returns the explicitly-named ones.
    pub fn candidate_instances(&self) -> Vec<InstanceId> {
        let mut out = self.allowed_instances.clone();
        for (inst, _) in &self.allowed_tools {
            if !out.contains(inst) {
                out.push(inst.clone());
            }
        }
        // Facade-projected builtins are candidates when their backing facade is
        // granted, so `list_visible_tools` selects the server for facade-only
        // loadouts (`director` holds `facade:shell`/`facade:shell_write` but no
        // instance grant and no `*`; wrong at HEAD before this fix — `musician`
        // grants NO shell facade at all, see
        // `assets/defaults/rc/musician/create/S10-binding.kai`). Without this
        // the projected instance would never reach the per-tool filter.
        for (inst, facade) in FACADE_PROJECTED_INSTANCES {
            let id = InstanceId::new(*inst);
            if self.facade_granted(facade) && !out.contains(&id) {
                out.push(id);
            }
        }
        out
    }

    pub fn resolve(&self, visible_name: &str) -> Option<&ResolvedName> {
        self.name_map.get(visible_name)
    }

    /// Merge a freshly-computed `(instance, tool) → visible_name` map into
    /// the sticky `name_map`. Existing entries win (D-20).
    pub fn apply_resolutions(&mut self, resolutions: Vec<(ResolvedName, String)>) {
        let mut already_resolved: std::collections::HashSet<ResolvedName> =
            self.name_map.values().cloned().collect();

        for ((instance, tool), visible_name) in resolutions {
            let pair = (instance, tool);
            if already_resolved.contains(&pair) {
                continue;
            }
            if self.name_map.contains_key(&visible_name) {
                continue;
            }
            self.name_map.insert(visible_name, pair.clone());
            already_resolved.insert(pair);
        }
    }
}

#[cfg(test)]
mod tests {

    /// Falsified by a `covers` that does not know a facade projects its tools.
    #[test]
    fn a_facade_covers_the_builtin_tools_it_projects() {
        let shell = Capability::Facade("shell".into());
        let tool = |i: &str| Capability::Tool { instance: InstanceId::new(i), tool: "x".into() };
        for projected in ["builtin.shell", "builtin.shell_operations", "builtin.shell_check"] {
            assert!(shell.covers(&Capability::Instance(InstanceId::new(projected))), "{projected}");
            assert!(shell.covers(&tool(projected)), "{projected}");
            assert!(Capability::AllFacades.covers(&tool(projected)), "{projected}");
        }
        assert!(!shell.covers(&tool("builtin.shell_readonly")), "that one is facade:shell_readonly's");
        assert!(Capability::Facade("shell_readonly".into()).covers(&tool("builtin.shell_readonly")));
        assert!(!shell.covers(&tool("builtin.file")));
        assert!(!Capability::Facade("edit_input".into()).covers(&tool("builtin.shell")));
        assert!(!tool("builtin.shell").covers(&shell), "the relation is not symmetric");
        assert!(!Capability::AllFacades.covers(&Capability::AllInstances));
    }

    /// Falsified by an Instance query that ignores facade projection while the
    /// Tool query honors it: the two must agree for every projected instance.
    #[test]
    fn instance_and_tool_queries_agree_for_a_facade_projected_instance() {
        for (instance, facade) in FACADE_PROJECTED_INSTANCES {
            let id = InstanceId::new(*instance);
            let mut b = ContextToolBinding::new();
            b.grant(Capability::Facade((*facade).into()));
            assert!(b.allows_tool(&id, "x"), "{instance}: tool");
            assert!(b.allows(&Capability::Instance(id.clone())), "{instance}: instance");
            assert!(b.is_allowed(&id), "{instance}: is_allowed");
            // The cover a revoke of the instance would need is the facade.
            assert_eq!(
                b.revoke_cover(&Capability::Instance(id.clone())),
                b.revoke_cover(&Capability::Tool { instance: id.clone(), tool: "x".into() }),
                "{instance}: revoke_cover"
            );
            assert_eq!(b.revoke_cover(&Capability::Instance(id.clone())), Some(format!("facade:{facade}")));
            // `facade:*` is the cover when it is what holds the facade.
            let mut all = ContextToolBinding::new();
            all.grant(Capability::AllFacades);
            assert_eq!(all.revoke_cover(&Capability::Instance(id.clone())), Some("facade:*".to_string()), "{instance}: all facades");
            assert_eq!(all.revoke_cover(&Capability::Facade((*facade).into())), Some("facade:*".to_string()));
            // Revoking the facade denies both.
            let revoked = b.clone().with_revocations(vec![Capability::Facade((*facade).into())]);
            assert!(!revoked.allows_tool(&id, "x"), "{instance}: tool after revoke");
            assert!(!revoked.allows(&Capability::Instance(id.clone())), "{instance}: instance after revoke");
            // Under a ceiling that holds the facade, both pass; under one without, both fail.
            let mut ceiling = ContextToolBinding::new();
            ceiling.grant(Capability::Facade((*facade).into()));
            let under = b.clone().with_ceiling(ceiling);
            assert!(under.allows_tool(&id, "x") && under.is_allowed(&id), "{instance}: ceiling holds the facade");
            let bare = b.clone().with_ceiling(ContextToolBinding::new());
            assert!(!bare.allows_tool(&id, "x") && !bare.is_allowed(&id), "{instance}: empty ceiling");
        }
    }

    /// Falsified by a check that reads the stored grants and the ceiling only.
    #[test]
    fn a_revocation_denies_what_a_stored_grant_still_holds() {
        let mut stored = ContextToolBinding::new();
        for cap in [Capability::Instance(InstanceId::new("builtin.file")), Capability::Drive, Capability::Facade("shell".into())] {
            stored.grant(cap);
        }
        let b = stored.with_revocations(vec![
            Capability::Tool { instance: InstanceId::new("builtin.file"), tool: "write".into() },
            Capability::Drive,
            Capability::Facade("shell".into()),
        ]);
        assert!(!b.allows(&Capability::Drive));
        assert!(!b.allows_tool(&InstanceId::new("builtin.file"), "write"));
        assert!(b.allows_tool(&InstanceId::new("builtin.file"), "read"), "only the revoked tool");
        assert!(b.allows(&Capability::Instance(InstanceId::new("builtin.file"))), "a narrow revocation leaves the instance");
        assert!(!b.allows(&Capability::Facade("shell".into())));
        assert!(!b.allows_tool(&InstanceId::new("builtin.shell"), "run"), "a revoked facade denies the tool it projects");
        assert!(b.cut_by_ceiling().is_empty(), "a revocation is not a ceiling cut");
        let effective = b.effective_stored().capabilities();
        assert!(effective.contains(&Capability::Instance(InstanceId::new("builtin.file"))), "the copy keeps what is not revoked: {effective:?}");
        assert!(!effective.contains(&Capability::Drive), "and drops what is: {effective:?}");
    }
    /// Falsified by an effective copy that keeps what the ceiling cuts.
    #[test]
    fn effective_stored_keeps_only_what_every_check_allows() {
        let mut stored = ContextToolBinding::new();
        for cap in [Capability::Drive, Capability::Exec, Capability::Instance(InstanceId::new("builtin.file")), Capability::Facade("shell".into())] {
            stored.grant(cap);
        }
        stored.name_map.insert("read".into(), (InstanceId::new("builtin.file"), "read".into()));
        let mut ceiling = ContextToolBinding::new();
        ceiling.grant(Capability::Drive);
        ceiling.grant(Capability::Facade("shell".into()));
        let effective = stored.with_ceiling(ceiling).effective_stored();
        assert!(effective.ceiling.is_none());
        assert_eq!(effective.capabilities(), vec![Capability::Facade("shell".into()), Capability::Drive]);
        assert!(effective.name_map.is_empty(), "a sticky name for a cut instance goes with it");
    }

    #[test]
    fn a_ceiling_bounds_every_query_including_wildcards() {
        let mut stored = ContextToolBinding::new();
        for cap in [Capability::AllInstances, Capability::AllFacades, Capability::Admin, Capability::Drive, Capability::Exec] {
            stored.grant(cap);
        }
        let mut ceiling = ContextToolBinding::new();
        ceiling.grant(Capability::Instance(InstanceId::new("builtin.file")));
        ceiling.grant(Capability::Facade("shell".into()));
        ceiling.grant(Capability::Drive);
        let b = stored.with_ceiling(ceiling);
        assert!(b.allows(&Capability::Instance(InstanceId::new("builtin.file"))));
        assert!(!b.allows(&Capability::Instance(InstanceId::new("builtin.block"))), "`*` is cut to the ceiling");
        assert!(b.allows_tool(&InstanceId::new("builtin.shell"), "shell"), "facade projection passes both");
        assert!(!b.allows(&Capability::Facade("shell_write".into())));
        assert!(!b.allows(&Capability::AllInstances));
        assert!(b.allows(&Capability::Drive) && b.has_authority("drive"));
        assert!(!b.allows(&Capability::Exec) && !b.has_authority("exec"));
        assert!(!b.is_admin() && !b.allows(&Capability::Admin));
    }

    #[test]
    fn a_wide_ceiling_grants_nothing_the_binding_lacks() {
        let mut stored = ContextToolBinding::new();
        stored.grant(Capability::Tool { instance: InstanceId::new("builtin.file"), tool: "read".into() });
        let mut ceiling = ContextToolBinding::new();
        for cap in [Capability::AllInstances, Capability::AllFacades, Capability::Drive] {
            ceiling.grant(cap);
        }
        let b = stored.with_ceiling(ceiling);
        assert!(b.allows_tool(&InstanceId::new("builtin.file"), "read"));
        assert!(!b.allows_tool(&InstanceId::new("builtin.file"), "write"));
        assert!(!b.allows(&Capability::Drive));
    }

    #[test]
    fn the_ceiling_is_never_stored() {
        let mut stored = ContextToolBinding::new();
        stored.grant(Capability::Drive);
        let b = stored.with_ceiling(ContextToolBinding::new());
        assert!(!b.allows(&Capability::Drive));
        let round: ContextToolBinding = serde_json::from_value(serde_json::to_value(&b).unwrap()).unwrap();
        assert!(round.allows(&Capability::Drive), "the stored grant survives; the ceiling does not");
    }

    use super::*;

    fn inst(s: &str) -> InstanceId {
        InstanceId::new(s)
    }

    #[test]
    fn empty_binding_denies_everything() {
        // Deny-by-default: a fresh/empty binding grants nothing.
        let b = ContextToolBinding::new();
        assert!(b.is_empty());
        assert!(!b.allows(&Capability::Tool {
            instance: inst("builtin.file"),
            tool: "read".into()
        }));
        assert!(!b.allows(&Capability::Instance(inst("builtin.file"))));
        assert!(!b.allows(&Capability::Facade("shell".into())));
        assert!(!b.is_admin());
    }

    #[test]
    fn all_instances_grants_every_tool_but_not_admin_or_facades() {
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllInstances);
        assert!(!b.is_empty());
        assert!(b.allows_tool(&inst("anything"), "any_tool"));
        assert!(b.allows(&Capability::Instance(inst("late.registered"))));
        // The whole point of a separate admin axis: "*" is not admin.
        assert!(!b.is_admin(), "all_instances must NOT imply admin");
        // And "*" does not grant facades.
        assert!(!b.allows(&Capability::Facade("shell".into())));
    }

    #[test]
    fn facade_shell_projects_the_builtin_shell_tool() {
        // The whole point: granting `facade:shell` (and nothing else — no `*`,
        // no instance grant) must light up the `builtin.shell` broker tool, so
        // a facade-only loadout (`director`) gets the model's safe shell.
        // (`musician` grants no shell facade at all — see
        // `assets/defaults/rc/musician/create/S10-binding.kai`.) This is what
        // keeps the RPC seam and the model tool single-axis.
        let mut b = ContextToolBinding::new();
        b.grant(Capability::Facade("shell".into()));
        assert!(
            b.allows_tool(&inst("builtin.shell"), "shell"),
            "facade:shell must project the builtin.shell tool"
        );
        assert!(
            b.candidate_instances().contains(&inst("builtin.shell")),
            "facade:shell must make builtin.shell a list_visible_tools candidate"
        );
    }

    #[test]
    fn facade_wildcard_projects_the_builtin_shell_tool() {
        // default/coder/mcp grant `facade:*` — that must cover the projection too.
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllFacades);
        assert!(b.allows_tool(&inst("builtin.shell"), "shell"));
        assert!(b.candidate_instances().contains(&inst("builtin.shell")));
    }

    #[test]
    fn no_facade_denies_the_builtin_shell_tool() {
        // A role without a shell facade: the shell tool must stay hidden and
        // uncallable — the projection is the ONLY path to it for a non-`*` role.
        let mut b = ContextToolBinding::new();
        b.grant(Capability::Tool {
            instance: inst("builtin.file"),
            tool: "read".into(),
        });
        assert!(
            !b.allows_tool(&inst("builtin.shell"), "shell"),
            "without facade:shell, the builtin.shell tool must be denied"
        );
        assert!(!b.candidate_instances().contains(&inst("builtin.shell")));
    }

    #[test]
    fn unrelated_facade_does_not_project_the_shell_tool() {
        // facade:edit_input is a different surface; it must NOT grant shell.
        let mut b = ContextToolBinding::new();
        b.grant(Capability::Facade("edit_input".into()));
        assert!(!b.allows_tool(&inst("builtin.shell"), "shell"));
        assert!(!b.candidate_instances().contains(&inst("builtin.shell")));
    }

    #[test]
    fn authority_caps_are_explicit_and_not_implied_by_star() {
        // The whole point: a broad loadout ("*" + "facade:*" + admin)
        // must NOT silently grant any kj authority verb.
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllInstances);
        b.grant(Capability::AllFacades);
        b.grant(Capability::Admin);
        for cap in [
            Capability::Drive,
            Capability::Fork,
            Capability::Drift,
            Capability::Transport,
            Capability::Cc,
            Capability::Listen,
            Capability::Render,
            Capability::Operator,
            Capability::ConfigWrite,
            Capability::Exec,
            Capability::Editor,
            Capability::System,
            Capability::House,
            Capability::Supervise,
            Capability::ContextServers,
        ] {
            assert!(
                !b.allows(&cap),
                "broad loadout must NOT imply authority {:?}",
                cap.authority_name()
            );
        }
    }

    #[test]
    fn authority_grant_revoke_round_trips_each_variant() {
        for cap in [
            Capability::Drive,
            Capability::Fork,
            Capability::Drift,
            Capability::Transport,
            Capability::Cc,
            Capability::Listen,
            Capability::Render,
            Capability::Operator,
            Capability::ConfigWrite,
            Capability::Exec,
            Capability::Editor,
            Capability::System,
            Capability::House,
            Capability::Supervise,
            Capability::ContextServers,
        ] {
            let mut b = ContextToolBinding::new();
            assert!(!b.allows(&cap), "{cap:?} granted on a fresh binding");
            b.grant(cap.clone());
            assert!(b.allows(&cap), "{cap:?} not allowed after grant");
            let name = cap.authority_name().expect("authority has a token");
            assert!(b.has_authority(name), "{name} missing from set after grant");
            // Granting one authority must not leak to the siblings.
            for other in KNOWN_AUTHORITIES {
                if *other != name {
                    assert!(!b.has_authority(other), "{name} grant leaked to {other}");
                }
            }
            b.revoke_cap(&cap);
            assert!(!b.allows(&cap), "{cap:?} survived revoke");
            assert!(b.is_empty(), "binding not empty after revoking sole authority");
        }
    }

    /// Listen and Render are separate music authorities: each grants only
    /// itself, and a ceiling that lacks one cuts it even when stored.
    #[test]
    fn music_authorities_are_independent_and_bounded_by_the_ceiling() {
        let mut listen = ContextToolBinding::new();
        listen.grant(Capability::Listen);
        assert!(listen.allows(&Capability::Listen));
        assert!(!listen.allows(&Capability::Render), "listen does not imply render");
        let mut render = ContextToolBinding::new();
        render.grant(Capability::Render);
        assert!(render.allows(&Capability::Render));
        assert!(!render.allows(&Capability::Listen), "render does not imply listen");

        let mut stored = ContextToolBinding::new();
        stored.grant(Capability::Listen);
        stored.grant(Capability::Render);
        let mut ceiling = ContextToolBinding::new();
        ceiling.grant(Capability::Listen);
        let bounded = stored.clone().with_ceiling(ceiling);
        assert!(bounded.allows(&Capability::Listen), "under the ceiling");
        assert!(!bounded.allows(&Capability::Render), "above the ceiling");
        assert_eq!(bounded.cut_by_ceiling(), vec![Capability::Render]);
        let revoked = stored.clone().with_revocations(vec![Capability::Listen]);
        assert!(!revoked.allows(&Capability::Listen), "a revocation denies listen");
        assert!(revoked.allows(&Capability::Render), "and leaves render");
    }

    fn scoped(ctx: ContextId, name: &str) -> InstanceId {
        InstanceId::new(format!("{CONTEXT_SCOPED_PREFIX}{}.{name}", ctx.to_hex()))
    }

    /// A converted-style binding: `stored` holds the instance, the ceiling
    /// names only `context-servers`, both read for `ctx`.
    fn read_for(ctx: ContextId, held: &[InstanceId], ceiling_has: bool) -> ContextToolBinding {
        let mut stored = ContextToolBinding::new();
        for i in held {
            stored.grant(Capability::Instance(i.clone()));
        }
        let mut ceiling = ContextToolBinding::new();
        if ceiling_has {
            ceiling.grant(Capability::ContextServers);
        }
        stored.with_ceiling(ceiling).with_scope(ctx)
    }

    /// Falsified by a ceiling that cannot admit a context-scoped instance, or
    /// one that admits another context's.
    #[test]
    fn context_servers_admits_only_this_contexts_scoped_instances() {
        let (me, other) = (ContextId::new(), ContextId::new());
        let mine = scoped(me, "srv");
        let theirs = scoped(other, "srv");
        let b = read_for(me, &[mine.clone(), theirs.clone()], true);
        assert!(b.is_allowed(&mine), "own scoped instance");
        assert!(b.allows_tool(&mine, "t"), "Instance and Tool queries agree");
        assert!(!b.is_allowed(&theirs), "another context's instance is never admitted");
        assert!(!b.allows_tool(&theirs, "t"));
        // The prefix match is exact: a hex that merely starts with ours, or no
        // separator, is not ours.
        let longer = InstanceId::new(format!("{CONTEXT_SCOPED_PREFIX}{}x.srv", me.to_hex()));
        assert!(!read_for(me, &[longer.clone()], true).is_allowed(&longer));
        // Without the entry in the ceiling the stored grant is cut.
        assert!(!read_for(me, &[mine.clone()], false).is_allowed(&mine));
        // The entry raises the ceiling only: the stored binding must hold it.
        assert!(!read_for(me, &[], true).is_allowed(&mine));
        // Nothing but context-scoped instances of this context rides on it.
        let mut stored = ContextToolBinding::new();
        stored.grant(Capability::Instance(InstanceId::new("builtin.file")));
        let mut ceiling = ContextToolBinding::new();
        ceiling.grant(Capability::ContextServers);
        assert!(!stored.with_ceiling(ceiling).with_scope(me).is_allowed(&InstanceId::new("builtin.file")));
    }

    /// Falsified by a binding with no scope treating `context-servers` as
    /// covering something.
    #[test]
    fn context_servers_without_a_scope_covers_nothing() {
        let me = ContextId::new();
        let mine = scoped(me, "srv");
        let mut stored = ContextToolBinding::new();
        stored.grant(Capability::Instance(mine.clone()));
        let mut ceiling = ContextToolBinding::new();
        ceiling.grant(Capability::ContextServers);
        let b = stored.with_ceiling(ceiling);
        assert!(b.scope.is_none() && !b.is_allowed(&mine));
        assert!(!Capability::ContextServers.covers(&Capability::Instance(mine.clone())));
        assert!(!Capability::ContextServers.covers_in(&Capability::Instance(mine), None));
    }

    /// Falsified by `*` implying `context-servers` or the reverse.
    #[test]
    fn star_and_context_servers_imply_nothing_of_each_other() {
        let me = ContextId::new();
        let mut star = ContextToolBinding::new();
        star.grant(Capability::AllInstances);
        assert!(!star.allows(&Capability::ContextServers));
        assert!(!star.clone().with_scope(me).is_allowed(&scoped(me, "srv")), "`*` still excludes scoped ids");
        let mut cs = ContextToolBinding::new();
        cs.grant(Capability::ContextServers);
        assert!(!cs.allows(&Capability::AllInstances));
        assert!(!cs.is_allowed(&InstanceId::new("builtin.file")));
        assert!(!Capability::AllInstances.covers(&Capability::ContextServers));
        assert!(!Capability::ContextServers.covers(&Capability::AllInstances));
        assert!(!Capability::ContextServers.covers_in(&Capability::Instance(InstanceId::new("builtin.file")), Some(me)));
    }

    /// Falsified by dropping `builtin.console` from [`OPT_IN_INSTANCES`]: `*`
    /// would then grant every ordinary context the assist's `propose`.
    #[test]
    fn star_does_not_grant_the_console_assist_instance() {
        let mut star = ContextToolBinding::new();
        star.grant(Capability::AllInstances);
        let console = InstanceId::new("builtin.console");
        assert!(!star.is_allowed(&console) && !star.allows_tool(&console, "propose"));
        assert!(star.is_allowed(&InstanceId::new("builtin.file")), "`*` still covers an ordinary instance");
        let mut named = ContextToolBinding::new();
        named.grant(Capability::Instance(console.clone()));
        assert!(named.allows_tool(&console, "propose"), "naming it grants it");
    }

    /// Physical output is granted by name to one context: `*` does not cover
    /// it and a fork does not inherit it.
    #[test]
    fn the_perform_instance_is_granted_by_name_and_never_inherited() {
        let perform = InstanceId::new("builtin.perform");
        let mut star = ContextToolBinding::new();
        star.grant(Capability::AllInstances);
        assert!(!star.allows_tool(&perform, "play_note"), "`*` must not grant physical output");
        let mut named = ContextToolBinding::new();
        named.grant(Capability::Instance(perform.clone()));
        assert!(named.allows_tool(&perform, "play_note"), "naming it grants it");
        assert!(!named.without_not_inherited().allows_tool(&perform, "play_note"), "a fork's child starts without it");
    }

    /// Falsified by a revocation of `context-servers` that leaves the
    /// context's own scoped servers allowed, or one that widens to others.
    #[test]
    fn revoking_context_servers_denies_the_scoped_servers_it_covers() {
        let me = ContextId::new();
        let (a, b_) = (scoped(me, "a"), scoped(me, "b"));
        let held = read_for(me, &[a.clone(), b_.clone()], true);
        assert!(held.is_allowed(&a) && held.is_allowed(&b_));
        let broad = held.clone().with_revocations(vec![Capability::ContextServers]);
        assert!(!broad.is_allowed(&a) && !broad.is_allowed(&b_) && !broad.allows_tool(&a, "t"));
        let one = held.with_revocations(vec![Capability::Instance(a.clone())]);
        assert!(!one.is_allowed(&a) && one.is_allowed(&b_), "an instance revocation denies just that one");
    }

    #[test]
    fn authority_name_round_trips_known_tokens() {
        for token in KNOWN_AUTHORITIES {
            let cap = Capability::from_authority_name(token)
                .unwrap_or_else(|| panic!("{token} did not parse as an authority"));
            assert_eq!(cap.authority_name(), Some(*token));
        }
        assert!(Capability::from_authority_name("nope").is_none());
        assert!(Capability::AllInstances.authority_name().is_none());
    }

    #[test]
    fn all_facades_grants_every_facade() {
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllFacades);
        for f in KNOWN_FACADES {
            assert!(b.allows(&Capability::Facade((*f).into())));
        }
        assert!(!b.allows_tool(&inst("builtin.file"), "read"));
    }

    /// `commit_capture` gates `rpc.rs`'s `commit_capture` handler (the MIDI
    /// capture-commit RPC) the same way `shell`/`edit_input`/`submit_input`
    /// gate their own RPCs. A granular `facade:commit_capture` grant must
    /// pass `allows` on its own — not only via `facade:*` — and the name
    /// must be documented in `KNOWN_FACADES` so `kj binding allow
    /// facade:commit_capture` is discoverable.
    #[test]
    fn granular_commit_capture_grant_passes_allows() {
        let mut b = ContextToolBinding::new();
        assert!(!b.allows(&Capability::Facade("commit_capture".into())));
        b.grant(Capability::Facade("commit_capture".into()));
        assert!(b.allows(&Capability::Facade("commit_capture".into())));
        assert!(
            KNOWN_FACADES.contains(&"commit_capture"),
            "commit_capture must be listed in KNOWN_FACADES alongside the \
             other RPC facades",
        );
    }

    #[test]
    fn allows_matrix_instance_and_tool_grants() {
        let mut b = ContextToolBinding::new();

        b.grant(Capability::Instance(inst("file")));
        assert!(b.allows_tool(&inst("file"), "read"));
        assert!(b.allows_tool(&inst("file"), "write"));
        assert!(!b.allows_tool(&inst("block"), "read"), "other instance not granted");

        b.grant(Capability::Tool {
            instance: inst("block"),
            tool: "block_read".into(),
        });
        assert!(b.allows_tool(&inst("block"), "block_read"));
        assert!(
            !b.allows_tool(&inst("block"), "block_edit"),
            "tool grant must not leak to sibling tools"
        );

        // Facade goes through the SAME predicate, not a separate one.
        b.grant(Capability::Facade("shell".into()));
        assert!(b.allows(&Capability::Facade("shell".into())));
        assert!(!b.allows(&Capability::Facade("edit_input".into())));

        // `facade:shell` projects the writable shell and its background-job sibling.
        let mut cands = b.candidate_instances();
        cands.sort();
        assert_eq!(
            cands,
            vec![
                inst("block"), inst("builtin.shell"), inst("builtin.shell_check"),
                inst("builtin.shell_operations"), inst("file"),
            ],
            "facade:shell projects the writable shell, its check, and its background-job sibling"
        );

        // And `facade:shell_readonly` projects only the read-only shell — no background ops.
        let mut ro = ContextToolBinding::new();
        ro.grant(Capability::Facade("shell_readonly".into()));
        let mut rocands = ro.candidate_instances();
        rocands.sort();
        assert_eq!(
            rocands,
            vec![inst("builtin.shell_readonly")],
            "facade:shell_readonly must project only the read-only shell — background and shell_check are shell's"
        );
    }

    #[test]
    fn grant_is_idempotent_and_revoke_cap_is_surgical() {
        let mut b = ContextToolBinding::new();
        let tool = Capability::Tool {
            instance: inst("file"),
            tool: "read".into(),
        };
        b.grant(tool.clone());
        b.grant(tool.clone());
        assert_eq!(b.allowed_tools.len(), 1, "double-grant duplicated");

        b.grant(Capability::Tool {
            instance: inst("file"),
            tool: "write".into(),
        });
        b.revoke_cap(&tool);
        assert!(!b.allows_tool(&inst("file"), "read"));
        assert!(b.allows_tool(&inst("file"), "write"), "sibling tool grant survives");

        b.revoke(&inst("file"));
        assert!(b.is_empty(), "revoking instance cleared its tool grants");
    }

    #[test]
    fn grant_revoke_flags_roundtrip() {
        let mut b = ContextToolBinding::new();
        b.grant(Capability::Admin);
        assert!(b.is_admin());
        b.revoke_cap(&Capability::Admin);
        assert!(!b.is_admin());

        b.grant(Capability::AllInstances);
        b.grant(Capability::AllFacades);
        assert!(b.allows(&Capability::AllInstances));
        assert!(b.allows(&Capability::AllFacades));
        b.revoke_cap(&Capability::AllInstances);
        assert!(!b.allows_tool(&inst("x"), "y"));
    }

    #[test]
    fn apply_resolutions_is_sticky_across_calls() {
        let mut b = ContextToolBinding::new();
        let a = inst("a");
        let c = inst("b");

        b.apply_resolutions(vec![((a.clone(), "read".into()), "read".into())]);
        assert_eq!(b.resolve("read"), Some(&(a.clone(), "read".into())));

        b.apply_resolutions(vec![
            ((a.clone(), "read".into()), "read".into()),
            ((c.clone(), "read".into()), "b.read".into()),
        ]);
        assert_eq!(b.name_map.len(), 2);
        assert_eq!(b.resolve("read"), Some(&(a.clone(), "read".into())));
        assert_eq!(b.resolve("b.read"), Some(&(c, "read".into())));

        b.apply_resolutions(vec![((a.clone(), "read".into()), "renamed".into())]);
        assert_eq!(
            b.resolve("read"),
            Some(&(a, "read".into())),
            "sticky resolution was overwritten (D-20 violation)"
        );
        assert!(b.resolve("renamed").is_none());
    }

    #[test]
    fn revoke_drops_stale_name_map_entries() {
        let mut b = ContextToolBinding::new();
        let a = inst("a");
        let c = inst("b");

        b.allow(a.clone());
        b.allow(c.clone());
        b.apply_resolutions(vec![
            ((a.clone(), "read".into()), "a.read".into()),
            ((c.clone(), "write".into()), "b.write".into()),
        ]);
        assert_eq!(b.name_map.len(), 2);

        b.revoke(&a);
        assert!(!b.is_allowed(&a));
        assert!(b.name_map.values().all(|(inst, _)| inst != &a));
        assert_eq!(b.resolve("b.write"), Some(&(c, "write".into())));
    }
    #[test]
    fn all_instances_does_not_cover_a_context_scoped_instance() {
        let scoped = inst("context.0123456789abcdef0123456789abcdef.fixture");
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllInstances);
        assert!(!b.allows(&Capability::Instance(scoped.clone())));
        assert!(!b.allows_tool(&scoped, "fixture_echo"));
        assert!(!b.revoke_is_inert(&Capability::Instance(scoped.clone())));

        b.grant(Capability::Instance(scoped.clone()));
        assert!(b.allows_tool(&scoped, "fixture_echo"), "an explicit grant covers it");
    }

    /// `*` does not offer `done`: a broad loadout that picked it up by
    /// accident would change how every turn in the context ends.
    #[test]
    fn all_instances_does_not_cover_builtin_turn() {
        let turn = inst("builtin.turn");
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllInstances);
        assert!(!b.allows_tool(&turn, "done"));
        assert!(!b.revoke_is_inert(&Capability::Instance(turn.clone())));
        assert!(b.allows_tool(&inst("builtin.file"), "read"), "control: * still covers the rest");

        b.grant(Capability::Instance(turn.clone()));
        assert!(b.allows_tool(&turn, "done"), "an rc directory grants it by name");
    }

    /// The Monty lab's instance is opt-in in every build, not only where the
    /// lab is compiled: a stored `*` grant, revocation or authority ceiling
    /// must mean the same thing whichever binary reads it.
    #[test]
    fn all_instances_never_covers_builtin_monty_in_any_build() {
        let monty = inst("builtin.monty");
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllInstances);
        assert!(!b.allows_tool(&monty, "monty"));
        assert!(!b.ceiling_permits(&Capability::Instance(monty.clone())));
        assert!(!Capability::AllInstances.covers(&Capability::Instance(monty.clone())));
        assert_eq!(b.revoke_cover(&Capability::Instance(monty.clone())), None, "revoking it is not inert under *");
        assert!(b.allows_tool(&inst("builtin.file"), "read"), "control: * still covers the rest");

        b.grant(Capability::Instance(monty.clone()));
        assert!(b.allows_tool(&monty, "monty"), "only an explicit grant names it");
    }

    #[test]
    fn a_fork_copy_drops_context_scoped_grants() {
        let scoped = inst("context.0123456789abcdef0123456789abcdef.fixture");
        let mut b = ContextToolBinding::new();
        b.grant(Capability::AllInstances);
        b.grant(Capability::Instance(scoped.clone()));
        b.grant(Capability::Tool { instance: scoped.clone(), tool: "fixture_echo".into() });
        b.grant(Capability::Instance(inst("builtin.file")));
        b.apply_resolutions(vec![((scoped.clone(), "fixture_echo".into()), "fixture_echo".into())]);

        let child = b.without_context_scoped();
        assert!(!child.allows_tool(&scoped, "fixture_echo"));
        assert!(child.resolve("fixture_echo").is_none());
        assert!(child.all_instances);
        assert!(child.allows(&Capability::Instance(inst("builtin.file"))));
    }
}
