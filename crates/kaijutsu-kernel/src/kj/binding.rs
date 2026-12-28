//! `kj binding` — read and write a context's tool-capability allow-set.
//!
//! This is the rc-native setter the capability-policy work hangs off: rc
//! `.kai` create scripts call it to give an rc directory's contexts their loadout, and
//! external agents can call it through `shell`. It delegates to the
//! broker's binding API (`binding`/`set_binding`/`clear_binding`), which both
//! persists (`KernelDb`) and fires the per-tool add/remove notifications.
//!
//! ```text
//! kj binding show   [<ctx>]
//! kj binding allow  <cap> [<ctx>]
//! kj binding revoke <cap> [<ctx>]
//! kj binding reset  [<ctx>]          # clear → deny-all (deny-by-default)
//! kj binding profile <session|native> [<ctx>]
//! ```
//!
//! A `<cap>` is one of:
//!   • `builtin.file`              — instance-wide grant (every tool on it)
//!   • `builtin.file:read`         — a single tool on an instance
//!   • `facade:shell`              — a facade surface (shell / edit_input / submit_input)
//!   • `*`                         — every instance (explicit permissive)
//!   • `facade:*`                  — every facade surface
//!   • `admin`                     — binding-admin (write any context's loadout)
//!   • `drive`/`fork`/`drift`/`transport`/`cc`/`listen`/`render`/`operator`/`editor`
//!     — kj verb authorities (escalation-relevant kj subcommands; explicit,
//!     NOT implied by `*`) — `editor` gates a write through `kj vi`
//!     (`:w`, `ZZ`, `save`), `listen`/`render` gate music observation/rendering
//!
//! Semantics: **deny-by-default** — a context with no binding grants nothing.
//! The rc `create`/`fork` lifecycle assigns the initial loadout (broad roles
//! grant `*` + `facade:*`; read-only roles enumerate). `revoke` removes a
//! grant; it does not add a deny (denying one tool of an otherwise-allowed
//! instance is the dynamic hook layer's job, not the static allow-set).
//!
//! Write policy ([`KjDispatcher::authorize_binding_write`]): the rc lifecycle
//! (privileged kaish) or a `binding_admin` context may widen / target any
//! context; an ordinary context may only narrow (`revoke`/`reset`) **its own**
//! loadout — it cannot self-escalate even though `kj` bypasses `call_tool`.

use clap::{Parser, Subcommand};
use kaijutsu_types::ContextId;

use crate::mcp::{Capability, InstanceId};

use super::effect::{Classify, Effect};
use super::refs::resolve_context_arg;
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "binding",
    about = "Read and write a context's tool-capability allow-set",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct BindingArgs {
    #[command(subcommand)]
    command: BindingCommand,
}

#[derive(Subcommand, Debug)]
enum BindingCommand {
    /// Show a context's binding (deny-by-default if unbound).
    #[command(alias = "ls", alias = "list")]
    Show {
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        ctx: Option<String>,
    },
    /// Grant a capability (widen the loadout). Privileged/admin only. A converted
    /// character's context takes grants from its authority file: the rc lifecycle
    /// may only re-allow one the file gave this context, and a live root may switch
    /// on an optional entry.
    Allow {
        /// Capability: <instance> | <instance>:<tool> | facade:<name> | * |
        /// facade:* | admin | drive | fork | drift | transport | cc | listen |
        /// render | supervise | operator | config-write | exec | editor | system |
        /// house | catalog | context-servers
        cap: String,
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        ctx: Option<String>,
    },
    /// Revoke a capability (narrow the loadout).
    Revoke {
        /// Capability to revoke (same forms as `allow`)
        cap: String,
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        ctx: Option<String>,
    },
    /// Rewrite a converted context's binding from its character's authority file
    /// (grants, activated optional entries, minus revocations). Live root only; runs no rc.
    Refresh {
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        ctx: Option<String>,
    },
    /// Clear the binding → deny-all (deny-by-default).
    Reset {
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        ctx: Option<String>,
    },
    /// Check that a grant profile fits the context's stored placement: exit 0
    /// when it fits, exit 1 when it does not. `session` fits a context an
    /// external client drives; `native` fits a context the kernel runs. It
    /// grants nothing itself: run it first under `set -e`, then the profile's
    /// `kj binding allow` lines. It reads the stored placement, never
    /// `KJ_PLACEMENT`.
    Profile {
        /// Profile: session | native
        #[arg(value_parser = ["session", "native"])]
        profile: String,
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        ctx: Option<String>,
    },
}

/// Parse a capability token. Order matters: the wildcards and the `facade:`
/// prefix are checked before the generic `instance:tool` split so a facade name
/// containing no colon still routes correctly.
///
/// Wildcards make default-permissive explicit (deny-by-default everywhere else):
///   `*`        → every broker instance (`AllInstances`)
///   `facade:*` → every facade surface (`AllFacades`)
///   `admin`    → binding-admin (may write any context's loadout)
pub(crate) fn parse_capability(s: &str) -> Result<Capability, String> {
    match s {
        "*" => return Ok(Capability::AllInstances),
        "facade:*" => return Ok(Capability::AllFacades),
        "admin" => return Ok(Capability::Admin),
        _ => {}
    }
    // Authority caps: bare-word kj verb grants (drive/fork/drift/transport/
    // operator), explicit and not implied by `*`. Checked before the generic
    // `instance:tool` split since they contain no colon.
    if let Some(cap) = Capability::from_authority_name(s) {
        return Ok(cap);
    }
    if let Some(rest) = s.strip_prefix("facade:") {
        if rest.is_empty() {
            return Err("kj binding: `facade:` needs a name (e.g. facade:shell)".into());
        }
        return Ok(Capability::Facade(rest.to_string()));
    }
    if let Some((inst, tool)) = s.split_once(':') {
        if inst.is_empty() || tool.is_empty() {
            return Err(format!(
                "kj binding: invalid capability '{s}' — expected instance:tool"
            ));
        }
        return Ok(Capability::Tool {
            instance: InstanceId::new(inst),
            tool: tool.to_string(),
        });
    }
    if s.is_empty() {
        return Err("kj binding: a capability is required".into());
    }
    Ok(Capability::Instance(InstanceId::new(s)))
}

impl KjDispatcher {
    pub(crate) async fn dispatch_binding(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        // Empty argv defaults to `show` (the original `unwrap_or("show")`), so
        // synthesize that subcommand rather than rendering help.
        let parsed = if argv.is_empty() {
            BindingArgs {
                command: BindingCommand::Show { ctx: None },
            }
        } else {
            match super::parse_args::<BindingArgs>("binding", argv) {
                Ok(p) => p,
                Err(answer) => return answer,
            }
        };

        match parsed.command {
            BindingCommand::Show { ctx } => self.binding_show(ctx.as_deref(), caller).await,
            BindingCommand::Allow { cap, ctx } => {
                self.binding_mutate(&cap, ctx.as_deref(), caller, true).await
            }
            BindingCommand::Revoke { cap, ctx } => {
                self.binding_mutate(&cap, ctx.as_deref(), caller, false).await
            }
            BindingCommand::Refresh { ctx } => self.binding_refresh(ctx.as_deref(), caller).await,
            BindingCommand::Reset { ctx } => self.binding_reset(ctx.as_deref(), caller).await,
            BindingCommand::Profile { profile, ctx } => self.binding_profile(&profile, ctx.as_deref(), caller),
        }
    }

    /// What `kj binding allow` refuses `caller` before it writes, for
    /// [`Self::hold_for_person`].
    pub(super) async fn binding_allow_refusal(&self, cap: &str, ctx: Option<&str>, caller: &KjCaller) -> Result<(), KjResult> {
        let cap = parse_capability(cap).map_err(KjResult::Err)?;
        let target = {
            let db = self.kernel_db().lock();
            resolve_context_arg(ctx, caller, &db).map_err(KjResult::Err)?
        };
        if self.converted_widening(caller, target, &cap).map_err(KjResult::Err)?.is_none() {
            self.authorize_binding_write(caller, target, true).await.map_err(KjResult::Err)?;
        }
        Ok(())
    }

    /// `kj binding profile`: refuse a profile that does not fit the stored
    /// placement, so a forged environment cannot select another profile.
    fn binding_profile(&self, profile: &str, ctx: Option<&str>, caller: &KjCaller) -> KjResult {
        use crate::kernel_db::ContextPlacement;
        let db = self.kernel_db().lock();
        let ctx_id = match resolve_context_arg(ctx, caller, &db) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj binding profile: {e}")),
        };
        let placement = match db.context_placement(ctx_id) {
            Ok(placement) => placement,
            Err(e) => return KjResult::Err(format!("kj binding profile: {e}")),
        };
        let fits = match placement {
            ContextPlacement::Client => "session",
            ContextPlacement::Kernel => "native",
        };
        let name = db.context_name(ctx_id);
        if profile != fits {
            return KjResult::Err(format!(
                "kj binding profile: context {name} has placement {}, which fits the `{fits}` profile, not `{profile}`; \
                 nothing was granted. Request `kj binding profile '{fits}'`",
                placement.as_str()
            ));
        }
        KjResult::ok_with_data(
            format!("context {name} has placement {}; the `{profile}` profile fits", placement.as_str()),
            serde_json::json!({ "context_id": ctx_id.to_hex(), "profile": profile, "placement": placement.as_str() }),
        )
    }

    async fn binding_show(&self, ctx: Option<&str>, caller: &KjCaller) -> KjResult {
        let ctx_id = {
            let db = self.kernel_db().lock();
            match resolve_context_arg(ctx, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(e),
            }
        };

        let held = match self.kernel().broker().binding_if_any(&ctx_id).await {
            Ok(held) => held,
            Err(e) => {
                return KjResult::Err(format!(
                    "kj binding show: the binding of context {} could not be read: {e}",
                    ctx_id.short()
                ));
            }
        };
        // With an authority ceiling, report what the checks admit and name the
        // stored entries the file cuts.
        let cut: Option<Vec<String>> = held
            .as_ref()
            .filter(|b| b.ceiling.is_some())
            .map(|b| b.cut_by_ceiling().iter().map(cap_label).collect());
        let binding = held.map(|b| if b.ceiling.is_some() { b.effective_stored() } else { b });
        let activated: Option<Vec<String>> = {
            let db = self.kernel_db().lock();
            let read = db.context_is_converted(ctx_id).and_then(|converted| {
                converted.then(|| db.binding_activations(ctx_id)).transpose()
            });
            match read {
                Ok(activations) => activations.map(|caps| caps.iter().map(cap_label).collect()),
                Err(e) => return KjResult::Err(format!("kj binding show: activations: {e}")),
            }
        };
        let data = match &binding {
            None => serde_json::json!({
                "context_id": ctx_id.to_hex(),
                "bound": false,
                "instances": [],
                "tools": [],
                "facades": [],
            }),
            Some(b) => serde_json::json!({
                "context_id": ctx_id.to_hex(),
                "bound": true,
                "all_instances": b.all_instances,
                "all_facades": b.all_facades,
                "admin": b.binding_admin,
                "instances": b.allowed_instances.iter().map(|i| i.as_str()).collect::<Vec<_>>(),
                "tools": b.allowed_tools.iter()
                    .map(|(i, t)| format!("{}:{}", i.as_str(), t))
                    .collect::<Vec<_>>(),
                "facades": b.allowed_facades.clone(),
                "authorities": b.authorities.iter().cloned().collect::<Vec<_>>(),
                "cut_by_authority_file": cut,
                "activated_optional": activated,
            }),
        };

        let text = match &binding {
            None => format!(
                "context {}: no binding — denies all (deny-by-default; grant with `kj binding allow`)",
                ctx_id.short()
            ),
            Some(b) => {
                let instances = if b.allowed_instances.is_empty() {
                    "(none)".to_string()
                } else {
                    b.allowed_instances
                        .iter()
                        .map(|i| i.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let tools = if b.allowed_tools.is_empty() {
                    "(none)".to_string()
                } else {
                    b.allowed_tools
                        .iter()
                        .map(|(i, t)| format!("{}:{}", i.as_str(), t))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let facades = if b.allowed_facades.is_empty() {
                    "(none)".to_string()
                } else {
                    b.allowed_facades.join(", ")
                };
                let authorities = if b.authorities.is_empty() {
                    "(none)".to_string()
                } else {
                    b.authorities.iter().cloned().collect::<Vec<_>>().join(", ")
                };
                // Flags first — they dominate the granular lists (`*` allows every
                // instance regardless of the explicit list, etc.). Without this
                // line a broad binding misleadingly reads as all "(none)".
                let mut flags = Vec::new();
                if b.all_instances {
                    flags.push("* (all instances)");
                }
                if b.all_facades {
                    flags.push("facade:* (all facades)");
                }
                if b.binding_admin {
                    flags.push("admin");
                }
                let flags = if flags.is_empty() {
                    "(none)".to_string()
                } else {
                    flags.join(", ")
                };
                let cut_line = match cut.as_deref() {
                    Some(cut) if !cut.is_empty() => format!("\n  cut by authority file: {}", cut.join(", ")),
                    _ => String::new(),
                };
                let activated_line = match activated.as_deref() {
                    Some(list) if !list.is_empty() => format!("\n  activated optional: {}", list.join(", ")),
                    _ => String::new(),
                };
                format!(
                    "context {}:\n  grants: {flags}\n  instances: {instances}\n  tools: {tools}\n  facades: {facades}\n  authorities: {authorities}{cut_line}{activated_line}",
                    ctx_id.short()
                )
            }
        };
        KjResult::ok_with_data(text, data)
    }

    async fn binding_mutate(
        &self,
        cap: &str,
        ctx: Option<&str>,
        caller: &KjCaller,
        allow: bool,
    ) -> KjResult {
        let cap = match parse_capability(cap) {
            Ok(c) => c,
            Err(e) => return KjResult::Err(e),
        };
        let ctx_id = {
            let db = self.kernel_db().lock();
            match resolve_context_arg(ctx, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(e),
            }
        };

        // The whole binding is written back, so a write that lands after the
        // read sends this around again, checks and all.
        for _ in 0..crate::mcp::broker::BINDING_WRITE_ATTEMPTS {
            if let Some(result) = self.binding_mutate_once(&cap, ctx_id, caller, allow).await {
                return result;
            }
        }
        KjResult::Err(format!("kj binding: {}", crate::mcp::broker::binding_kept_changing(ctx_id)))
    }

    /// One attempt at `allow` or `revoke`; `None` when another write landed
    /// first and nothing was written.
    async fn binding_mutate_once(
        &self,
        cap: &Capability,
        ctx_id: ContextId,
        caller: &KjCaller,
        allow: bool,
    ) -> Option<KjResult> {
        let cap = cap.clone();
        // `allow` widens the loadout; `revoke` narrows it. Only the rc
        // lifecycle or a binding-admin context may widen / touch another
        // context — everyone else may only attenuate their own.
        let converted = if allow {
            match self.converted_widening(caller, ctx_id, &cap) {
                Ok(gate) => gate,
                Err(e) => return Some(KjResult::Err(e)),
            }
        } else {
            None
        };
        if converted.is_none()
            && let Err(e) = self.authorize_binding_write(caller, ctx_id, allow).await
        {
            return Some(KjResult::Err(e));
        }
        if let Some(gate) = &converted {
            if (gate.revoked || gate.blocked_by.is_some()) && caller.privileged {
                return Some(KjResult::ok(format!(
                    "{} stays revoked on context {}; the authority file grants it but this context gave it up",
                    cap_label(&cap),
                    ctx_id.short()
                )));
            }
        }

        let broker = self.kernel().broker();
        // The whole binding is written back, so a failed read must not stand in
        // for an empty one.
        let (mut binding, read_at) = match broker.binding_for_update(&ctx_id).await {
            Ok(read) => read,
            Err(e) => {
                return Some(KjResult::Err(format!(
                    "kj binding: nothing changed. The binding of context {} could not be read: {e}",
                    ctx_id.short()
                )));
            }
        };
        let mut revocation_undo = None;
        if allow {
            binding.grant(cap.clone());
        } else {
            // Refuse rather than report a revoke that changes nothing: a
            // broad flag out-ranks every granular entry, so clearing the
            // entry leaves the capability allowed.
            if let Some(broad) = binding.revoke_cover(&cap) {
                return Some(KjResult::Err(format!(
                    "kj binding revoke: nothing revoked — context {} holds '{broad}', \
                     which allows '{}' regardless of this grant. Revoke '{broad}' first, \
                     then allow back only what the context should keep.",
                    ctx_id.short(),
                    cap_label(&cap),
                )));
            }
            // On a converted context the revocation is stored, so one for an
            // entry the effective binding does not allow, and no activation
            // admits, would be stored for nothing.
            let (is_converted, activated) = {
                let db = self.kernel_db().lock();
                match db.context_is_converted(ctx_id).and_then(|c| {
                    let activated = c && db.binding_activations(ctx_id)?.contains(&cap);
                    Ok((c, activated))
                }) {
                    Ok(v) => v,
                    Err(e) => return Some(KjResult::Err(format!("kj binding: could not read the context's authority state: {e}"))),
                }
            };
            // With a missing or broken file the ceiling denies everything,
            // so the context's stored entries say what it holds.
            let file_usable = self.kernel_db().lock().context_authority_table(ctx_id).is_ok();
            let holds = if file_usable {
                binding.allows(&cap)
            } else {
                let mut stored = binding.clone();
                stored.ceiling = None;
                stored.allows(&cap)
            };
            if is_converted && !activated && !holds {
                return Some(KjResult::Err(format!(
                    "kj binding revoke: nothing revoked — context {} does not hold '{}'",
                    ctx_id.short(),
                    cap_label(&cap),
                )));
            }
            binding.revoke_cap(&cap);
            // A converted context keeps what was taken from it across refresh,
            // rebind, fork and rotation. Recorded before the write and put
            // back if the write is refused.
            let recorded = {
                let db = self.kernel_db().lock();
                db.context_is_converted(ctx_id).and_then(|converted| {
                    if converted { db.record_binding_revocation(ctx_id, &cap_label(&cap)).map(Some) } else { Ok(None) }
                })
            };
            match recorded {
                Ok(undo) => revocation_undo = undo,
                Err(e) => return Some(KjResult::Err(format!("kj binding: could not record the revocation: {e}"))),
            }
            // The write below diffs this binding against the cached one to
            // announce removed tools, so it carries the revocation just
            // recorded (`revoked` is a check, never stored).
            if revocation_undo.is_some() && !binding.revoked.contains(&cap) {
                binding.revoked.push(cap.clone());
            }
        }
        // A person's allow lifts the revocation and records the activation
        // before the write, which the ceiling must admit. A refused write puts
        // both back.
        let label = cap_label(&cap);
        let mut lifted = false;
        let mut activated = false;
        if let Some(gate) = &converted {
            let db = self.kernel_db().lock();
            let applied = (|| {
                if gate.revoked {
                    db.remove_binding_revocation(ctx_id, &label)?;
                    lifted = true;
                }
                if gate.activate && !db.binding_activations(ctx_id)?.contains(&cap) {
                    db.add_binding_activation(ctx_id, &label)?;
                    activated = true;
                }
                Ok::<_, crate::kernel_db::KernelDbError>(())
            })();
            if let Err(e) = applied {
                if activated {
                    let _ = db.remove_binding_activation(ctx_id, &label);
                }
                if lifted {
                    let _ = db.add_binding_revocation(ctx_id, &label);
                }
                return Some(KjResult::Err(format!("kj binding: {e}")));
            }
        }
        let written = broker.set_binding_if_unchanged(ctx_id, binding, read_at).await;
        if !matches!(written, Ok(true)) {
            if let Some(undo) = &revocation_undo {
                let _ = self.kernel_db().lock().undo_binding_revocation(ctx_id, undo);
            }
            if converted.is_some() {
                let db = self.kernel_db().lock();
                if activated {
                    let _ = db.remove_binding_activation(ctx_id, &label);
                }
                if lifted {
                    let _ = db.add_binding_revocation(ctx_id, &label);
                }
            }
            return match written {
                Err(e) => Some(KjResult::Err(format!("kj binding: {e}"))),
                Ok(_) => None,
            };
        }

        let verb = if allow { "allowed" } else { "revoked" };
        Some(KjResult::ok(format!("{verb} {} on context {}", cap_label(&cap), ctx_id.short())))
    }

    /// `kj binding refresh`: rewrite a converted context's stored binding
    /// from its character's file (grants, activated optional entries, minus
    /// recorded revocations). A person's act; it runs no rc script.
    async fn binding_refresh(&self, ctx: Option<&str>, caller: &KjCaller) -> KjResult {
        let (ctx_id, new, name, old, file_grants) = {
            let db = self.kernel_db().lock();
            let ctx_id = match resolve_context_arg(ctx, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(e),
            };
            if !is_live_root(&db, caller) {
                return KjResult::Err(
                    "kj binding refresh: only a live root character (a person at the console) may refresh a binding; \
                     the rc lifecycle and binding-admin contexts may not"
                        .into(),
                );
            }
            let table = match db.context_authority_table(ctx_id) {
                Ok(Some(table)) => table,
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj binding refresh: context {} has no authority file to refresh from; its performer is not converted",
                        ctx_id.short()
                    ));
                }
                Err(e) => return KjResult::Err(format!("kj binding refresh: {e}")),
            };
            let new = match db.realized_binding(ctx_id, &table) {
                Ok(b) => b,
                Err(e) => return KjResult::Err(format!("kj binding refresh: {e}")),
            };
            let old = match db.get_context_binding(ctx_id) {
                Ok(old) => old.unwrap_or_default(),
                Err(e) => return KjResult::Err(format!("kj binding refresh: nothing changed. The stored binding could not be read: {e}")),
            };
            (ctx_id, new, db.context_name(ctx_id), old, table.grants)
        };
        let labels = |b: &crate::mcp::ContextToolBinding| -> Vec<String> { b.capabilities().iter().map(cap_label).collect() };
        let (before, after) = (labels(&old), labels(&new));
        let added: Vec<_> = after.iter().filter(|l| !before.contains(l)).cloned().collect();
        let removed: Vec<_> = before.iter().filter(|l| !after.contains(l)).cloned().collect();
        // The file's grants are now in the context: an rc allow may repeat them.
        // Binding and basis land in one transaction.
        if let Err(e) = self.kernel().broker().set_binding_with_basis(ctx_id, new, &file_grants).await {
            return KjResult::Err(format!("kj binding refresh: {e}"));
        }
        KjResult::ok(format!(
            "refreshed context {name} from its authority file (no rc script ran); added: [{}], removed: [{}]",
            added.join(", "),
            removed.join(", ")
        ))
    }

    /// The gate for `allow` on a converted context, or `None` when its
    /// performer is not converted. Grants come from the authority file: the
    /// rc lifecycle may repeat one, a live root may switch on an entry under
    /// the ceiling, and no one may add anything above it.
    fn converted_widening(&self, caller: &KjCaller, target: ContextId, cap: &Capability) -> Result<Option<ConvertedGate>, String> {
        let db = self.kernel_db().lock();
        if !db.context_is_converted(target).map_err(|e| format!("kj binding: {e}"))? {
            return Ok(None);
        }
        let mut table = db
            .context_authority_table(target)
            .map_err(|e| format!("kj binding: {e}"))?
            .ok_or_else(|| "kj binding: the context has no performer to take authority from".to_string())?;
        // The file's entries are read for the target: `context-servers`
        // admits the target's own scoped instances and no other context's.
        table.grants = table.grants.with_scope(target);
        table.ceiling = table.ceiling.with_scope(target);
        let own_scoped = Capability::ContextServers.covers_in(cap, Some(target));
        let label = cap_label(cap);
        let name = db.context_name(target);
        let character = db
            .get_context(target)
            .ok()
            .flatten()
            .and_then(|row| row.performer)
            .and_then(|p| db.get_character(p).ok().flatten())
            .map(|c| c.name)
            .unwrap_or_default();
        let placement = db.context_placement(target).map(crate::authority::placement_table).unwrap_or("native");
        let path = format!("rc/{character}/authority.toml");
        let file = format!("{path}, placement {placement}");
        // The rc lifecycle's refusals are kept for the create report; the
        // record carries the entry, placement, and path, never text.
        let deny = |reply: String| -> Result<Option<ConvertedGate>, String> {
            if !caller.privileged {
                return Err(reply);
            }
            let denial = crate::kernel_db::AuthorityDenial { entry: label.clone(), placement: placement.to_string(), file: path.clone() };
            match db.record_authority_denial(target, &denial) {
                Ok(()) => Err(reply),
                Err(e) => Err(format!("{reply}; recording the refusal for the create report also failed: {e}")),
            }
        };
        if !table.ceiling.ceiling_permits(cap) {
            return deny(format!(
                "kj binding: '{label}' is above what {character}'s authority file ({file}) allows context {name}; \
                 grants come from that file for every caller"
            ));
        }
        let revocations = db.binding_revocations(target).map_err(|e| format!("kj binding: {e}"))?;
        let revoked = revocations.contains(cap);
        // A broader revocation stands over the entries it covers.
        let blocked_by = revocations.iter().find(|r| *r != cap && r.covers_in(cap, Some(target))).map(cap_label);
        // A grant the kernel never wrote into this context (not in its basis)
        // and the context never gave up is the file's gain: it reaches the
        // context through a refresh, not through allow. Held or not: a reset
        // context may take back what the file gave it.
        let gained = || -> Result<(), String> {
            let in_basis = db.seeded_binding_basis(target, &table).map_err(|e| format!("kj binding: {e}"))?.allows(cap);
            // A context's own scoped instance is never a grant the file
            // names; `context-servers` raising the ceiling is the file's part.
            if !revoked && !in_basis && !own_scoped {
                return Err(format!(
                    "kj binding: '{label}' is a grant in {character}'s file ({file}) that context {name} does not hold; \
                     run `kj binding refresh '{name}'` to bring the file's grants in"
                ));
            }
            Ok(())
        };
        if caller.privileged {
            if table.grants.ceiling_permits(cap) {
                if blocked_by.is_some() {
                    return Ok(Some(ConvertedGate { revoked, blocked_by, activate: false }));
                }
                if let Err(e) = gained() {
                    return deny(e);
                }
                return Ok(Some(ConvertedGate { revoked, blocked_by, activate: false }));
            }
            return deny(format!(
                "kj binding: '{label}' is not in {character}'s grants ({file}); grants come from that file, not from rc scripts. \
                 A person turns on an optional entry with `kj binding allow` from the console"
            ));
        }
        if is_live_root(&db, caller) {
            if let Some(broader) = &blocked_by {
                return Err(format!(
                    "kj binding: '{label}' is revoked on context {name} while the broader '{broader}' stays revoked; \
                     allow '{broader}' first"
                ));
            }
            // An optional `context-servers` that was switched on admits the
            // context's own scoped instances like a grant would.
            let activated_context_servers = own_scoped
                && db.binding_activations(target).map_err(|e| format!("kj binding: {e}"))?.contains(&Capability::ContextServers);
            if !table.grants.ceiling_permits(cap) && !activated_context_servers {
                // Only an entry listed under `optional`, exactly, is switched on.
                if table.optional.contains(cap) {
                    return Ok(Some(ConvertedGate { revoked, blocked_by, activate: true }));
                }
                let listed: Vec<String> = table.optional.iter().filter(|o| o.covers_in(cap, Some(target))).map(cap_label).collect();
                return Err(format!(
                    "kj binding: '{label}' is not listed under optional in {character}'s file ({file}); \
                     only a listed entry can be switched on{}",
                    if listed.is_empty() { String::new() } else { format!(": allow '{}' instead", listed.join("', '")) }
                ));
            }
            gained()?;
            return Ok(Some(ConvertedGate { revoked, blocked_by, activate: false }));
        }
        Err(format!(
            "kj binding: context {name} is performed by {character}, whose grants come from {file}; \
             only a person at the console may switch on an optional entry, and nothing widens it otherwise"
        ))
    }

    async fn binding_reset(&self, ctx: Option<&str>, caller: &KjCaller) -> KjResult {
        let ctx_id = {
            let db = self.kernel_db().lock();
            match resolve_context_arg(ctx, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(e),
            }
        };
        // reset clears the binding → deny-all. Pure attenuation, so an ordinary
        // context may reset itself; targeting another context still needs admin.
        if let Err(e) = self.authorize_binding_write(caller, ctx_id, false).await {
            return KjResult::Err(e);
        }
        // A context from before the grant basis is seeded from what it holds,
        // while it still holds it: after the clear there is nothing to read.
        {
            let db = self.kernel_db().lock();
            // Narrowing needs no file: with a missing or broken one there is
            // no basis to seed, and the reset still clears the binding.
            let seeded = match db.context_authority_table(ctx_id) {
                Ok(Some(table)) => db.seeded_binding_basis(ctx_id, &table).map(|_| ()),
                Ok(None) | Err(_) => Ok(()),
            };
            if let Err(e) = seeded {
                return KjResult::Err(format!("kj binding reset: could not read the context's grant basis: {e}"));
            }
        }
        if let Err(e) = self.kernel().broker().clear_binding(&ctx_id).await {
            return KjResult::Err(format!("kj binding reset: {e}"));
        }
        KjResult::ok(format!(
            "reset context {} — now denies all (deny-by-default; grant with `kj binding allow`)",
            ctx_id.short()
        ))
    }

    /// Authorize a binding *write* on `target` from `caller`. Three tiers:
    /// rc-privileged (the lifecycle assigning loadouts) → anything; a
    /// binding-admin context → anything, any target; otherwise → only narrowing
    /// (`widening == false`) of the caller's *own* context. Widening is `allow`
    /// (grant); narrowing is `revoke`/`reset`.
    async fn authorize_binding_write(
        &self,
        caller: &KjCaller,
        target: ContextId,
        widening: bool,
    ) -> Result<(), String> {
        if caller.privileged {
            return Ok(());
        }
        let caller_ctx = caller.inv.context_id;
        let is_admin = match caller_ctx {
            Some(c) => self
                .kernel()
                .broker()
                .binding(&c)
                .await
                .map(|b| b.is_admin())
                .unwrap_or(false),
            None => false,
        };
        if is_admin {
            return Ok(());
        }
        if caller_ctx != Some(target) {
            return Err("kj binding: only a binding-admin context (or the rc lifecycle) \
                 may modify another context's loadout"
                .to_string());
        }
        if widening {
            return Err("kj binding: this context may only narrow (revoke) its own loadout; \
                 widening needs a binding-admin context or the rc lifecycle"
                .to_string());
        }
        Ok(())
    }
}

/// What the converted-context gate decided for an `allow`.
struct ConvertedGate {
    /// The context gave this capability up; a person turning it on lifts that.
    revoked: bool,
    /// A broader revoked entry (as a label) that covers this one and stands.
    blocked_by: Option<String>,
    /// The entry is an `optional` one: allowing it records an activation.
    activate: bool,
}

/// A live root character (a person's hands) is acting; the rc lifecycle is not.
fn is_live_root(db: &crate::kernel_db::KernelDb, caller: &KjCaller) -> bool {
    !caller.privileged && db.get_character(caller.inv.actor_id).ok().flatten().is_some_and(|c| c.is_live_root())
}

pub(crate) fn cap_label(cap: &Capability) -> String {
    match cap {
        Capability::Instance(i) => i.as_str().to_string(),
        Capability::Tool { instance, tool } => format!("{}:{}", instance.as_str(), tool),
        Capability::Facade(name) => format!("facade:{name}"),
        Capability::AllInstances => "*".to_string(),
        Capability::AllFacades => "facade:*".to_string(),
        Capability::Admin => "admin".to_string(),
        Capability::Drive
        | Capability::Fork
        | Capability::Drift
        | Capability::Transport
        | Capability::Cc
        | Capability::Listen
        | Capability::Render
        | Capability::Operator
        | Capability::ConfigWrite
        | Capability::Catalog
        | Capability::System
        | Capability::House
        | Capability::Supervise
        | Capability::Exec
        | Capability::Editor
        | Capability::ContextServers => cap
            .authority_name()
            .expect("authority variant has a token")
            .to_string(),
    }
}

// Verb class: kj/effect.rs
impl Classify for BindingArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for BindingCommand {
    fn effect(&self) -> Effect {
        match self {
            BindingCommand::Show { .. } | BindingCommand::Profile { .. } => Effect::Read,
            BindingCommand::Allow { .. }
            | BindingCommand::Revoke { .. }
            | BindingCommand::Refresh { .. }
            | BindingCommand::Reset { .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{caller_with_context, performer_caller, register_context, test_dispatcher};
    use kaijutsu_types::PrincipalId;
    use crate::kj::test_helpers::argv;

    /// A binding that cannot be read is not an empty one: `allow` and `revoke`
    /// write the whole loadout back, so both refuse and leave it alone.
    #[tokio::test]
    async fn allow_and_revoke_refuse_an_unreadable_binding() {
        for verb in ["allow", "revoke"] {
            let d = test_dispatcher().await;
            let broker = d.kernel().broker();
            broker.set_db(d.kernel_db().clone()).await;
            let ctx = register_context(&d, Some("unreadable"), None, PrincipalId::system());
            let caller = KjCaller { privileged: true, ..caller_with_context(ctx) };
            let file = Capability::Instance(crate::mcp::InstanceId::new("builtin.file"));
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(file.clone());
            broker.set_binding(ctx, binding).await.unwrap();

            broker.fail_next_binding_read_for_test();
            let out = d.dispatch(&argv(&["binding", verb, "builtin.tasks"]), &caller).await;
            assert!(
                matches!(&out, KjResult::Err(message) if message.contains("could not be read")),
                "{verb}: {out:?}"
            );
            let stored = d.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap();
            assert_eq!(stored.capabilities(), vec![file], "{verb} must not rewrite the stored binding");
        }
    }

    /// `show` says what it could not read instead of reporting no binding or no
    /// activations.
    #[tokio::test]
    async fn show_reports_an_unreadable_binding() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("unreadable"), None, PrincipalId::system());
        d.kernel().broker().fail_next_binding_read_for_test();
        let caller = KjCaller { privileged: true, ..caller_with_context(ctx) };
        let out = d.dispatch(&argv(&["binding", "show"]), &caller).await;
        assert!(matches!(&out, KjResult::Err(m) if m.contains("could not be read")), "{out:?}");
    }

    /// `allow` and `revoke` write the whole binding back. A write that lands
    /// between their read and their write is kept.
    #[tokio::test]
    async fn allow_and_revoke_keep_a_concurrent_write() {
        let instance = |name: &str| Capability::Instance(crate::mcp::InstanceId::new(name));
        for (verb, target, other_adds, other_removes, expected) in [
            ("allow", "builtin.tasks", Some("builtin.shared"), None, vec!["builtin.file", "builtin.block", "builtin.shared", "builtin.tasks"]),
            ("allow", "builtin.tasks", None, Some("builtin.block"), vec!["builtin.file", "builtin.tasks"]),
            ("revoke", "builtin.file", Some("builtin.shared"), None, vec!["builtin.block", "builtin.shared"]),
        ] {
            let d = test_dispatcher().await;
            let broker = d.kernel().broker();
            broker.set_db(d.kernel_db().clone()).await;
            let ctx = register_context(&d, Some("raced"), None, PrincipalId::system());
            let caller = KjCaller { privileged: true, ..caller_with_context(ctx) };
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(instance("builtin.file"));
            binding.grant(instance("builtin.block"));
            broker.set_binding(ctx, binding.clone()).await.unwrap();

            let db = d.kernel_db().clone();
            broker.before_next_binding_write(move || {
                if let Some(name) = other_adds {
                    binding.grant(Capability::Instance(crate::mcp::InstanceId::new(name)));
                }
                if let Some(name) = other_removes {
                    binding.revoke_cap(&Capability::Instance(crate::mcp::InstanceId::new(name)));
                }
                db.lock().upsert_context_binding(ctx, &binding).unwrap();
            });
            let out = d.dispatch(&argv(&["binding", verb, target]), &caller).await;
            assert!(out.is_ok(), "{verb}: {}", out.message());

            let stored = d.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap();
            let expected: Vec<Capability> = expected.iter().map(|name| instance(name)).collect();
            assert_eq!(stored.capabilities(), expected, "{verb} {target}");
        }
    }

    /// Revoking under a broad `*` refuses instead of reporting a change it
    /// did not make.
    ///
    /// `allows` short-circuits on `all_instances`, and `revoke_cap` never
    /// touches that flag, so clearing a granular entry left the capability
    /// allowed. Every broad role grants `*` and a context may narrow itself,
    /// so this was the common path: the verb printed "revoked X" and nothing
    /// changed.
    #[tokio::test]
    async fn revoking_an_instance_under_a_star_binding_refuses_loudly() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("star-revoke"), None, PrincipalId::system());
        let caller = KjCaller { privileged: true, ..caller_with_context(ctx) };

        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(Capability::AllInstances);
        d.kernel().broker().set_binding(ctx, binding).await.unwrap();

        let out = d
            .dispatch(&argv(&["binding", "revoke", "builtin.file"]), &caller)
            .await;

        let msg = out.message();
        assert!(
            msg.contains("nothing revoked"),
            "an inert revoke must refuse, got: {msg}"
        );
        assert!(
            msg.contains("Revoke '*' first"),
            "the refusal must name the next step, got: {msg}"
        );

        // And the capability really is still allowed — the refusal is not
        // merely cosmetic caution.
        let after = d.kernel().broker().binding(&ctx).await.unwrap_or_default();
        assert!(
            after.allows(&Capability::Instance(InstanceId::new("builtin.file"))),
            "precondition of the whole finding: `*` still allows it"
        );
    }

    /// An rc script under `set -e` may name an opt-in builtin such as
    /// `builtin.perform` on a server that never registered it. The grant must
    /// succeed and stay inert, or that server could not create the
    /// character's contexts.
    #[tokio::test]
    async fn rc_may_allow_an_unregistered_builtin_on_a_kernel_without_it() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("perform-absent"), None, PrincipalId::system());
        d.kernel().broker().clear_binding(&ctx).await.unwrap();
        let perform = InstanceId::new("builtin.perform");
        assert!(!d.kernel().broker().list_instances().await.contains(&perform), "precondition: not registered");
        let caller = KjCaller { privileged: true, ..caller_with_context(ctx) };
        let r = d.dispatch(&argv(&["binding", "allow", "builtin.perform"]), &caller).await;
        assert!(!matches!(r, KjResult::Err(_)), "allow of an unregistered builtin.perform failed: {r:?}");
        let b = d.kernel().broker().binding(&ctx).await.expect("bound");
        assert!(b.allows_tool(&perform, "play_note"), "the grant is stored, though nothing serves it");
    }

    #[tokio::test]
    async fn kj_binding_allow_show_revoke_reset_round_trip() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("bind-test"), None, PrincipalId::system());
        // register_context grants a broad test loadout; clear it so this test
        // starts from the real deny-by-default state it asserts about.
        d.kernel().broker().clear_binding(&ctx).await.unwrap();
        // Widening (`allow`) requires a privileged (rc) or admin caller — the
        // rc lifecycle is what assigns loadouts. Simulate the rc path here.
        let caller = KjCaller {
            privileged: true,
            ..caller_with_context(ctx)
        };
        let file = InstanceId::new("builtin.file");

        // Granting one tool builds a loadout from deny-all (deny-by-default).
        let r = d
            .dispatch(&argv(&["binding", "allow", "builtin.file:read"]), &caller)
            .await;
        assert!(!matches!(r, KjResult::Err(_)), "allow failed: {r:?}");
        let b = d.kernel().broker().binding(&ctx).await.expect("bound");
        assert!(b.allows_tool(&file, "read"), "granted tool not allowed");
        assert!(!b.allows_tool(&file, "write"), "ungranted sibling leaked");

        // show returns structured data listing the grant.
        let show = d.dispatch(&argv(&["binding", "show"]), &caller).await;
        let data = match show {
            KjResult::Ok { data: Some(d), .. } => d,
            other => panic!("expected show data, got {other:?}"),
        };
        let tools = data["tools"].as_array().expect("tools array");
        assert_eq!(tools, &vec![serde_json::json!("builtin.file:read")]);

        // revoke removes the grant.
        let r = d
            .dispatch(&argv(&["binding", "revoke", "builtin.file:read"]), &caller)
            .await;
        assert!(!matches!(r, KjResult::Err(_)), "revoke failed: {r:?}");
        let b = d.kernel().broker().binding(&ctx).await.expect("still bound");
        assert!(!b.allows_tool(&file, "read"), "revoke did not remove grant");

        // reset clears the binding → deny-all (no row).
        let r = d.dispatch(&argv(&["binding", "reset"]), &caller).await;
        assert!(!matches!(r, KjResult::Err(_)), "reset failed: {r:?}");
        assert!(
            d.kernel().broker().binding(&ctx).await.is_none(),
            "reset should clear the binding"
        );
    }

    #[tokio::test]
    async fn loadout_write_guard_enforces_self_narrow_only() {
        // Deny-by-default + write policy: an ordinary (non-rc, non-admin)
        // context may narrow its OWN loadout but never widen, and never touch
        // another context.
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("ordinary"), None, PrincipalId::system());
        let other = register_context(&d, Some("other"), None, PrincipalId::system());
        // Clear the broad test loadout: this guard is about deny-by-default and
        // self-narrow-only, so both contexts must start from a clean slate.
        d.kernel().broker().clear_binding(&ctx).await.unwrap();
        d.kernel().broker().clear_binding(&other).await.unwrap();
        let file = InstanceId::new("builtin.file");

        // Seed a loadout as the rc lifecycle would (privileged).
        let rc = KjCaller {
            privileged: true,
            ..caller_with_context(ctx)
        };
        let r = d.dispatch(&argv(&["binding", "allow", "builtin.file:read"]), &rc).await;
        assert!(!matches!(r, KjResult::Err(_)), "rc allow failed: {r:?}");

        // Ordinary caller in `ctx` (not privileged, not admin).
        let me = performer_caller(&d, ctx);

        // Widen own loadout → DENIED.
        let r = d.dispatch(&argv(&["binding", "allow", "builtin.file:write"]), &me).await;
        assert!(matches!(r, KjResult::Err(_)), "self-widen must be denied");
        let b = d.kernel().broker().binding(&ctx).await.expect("bound");
        assert!(!b.allows_tool(&file, "write"), "denied widen still mutated");

        // Narrow own loadout → ALLOWED.
        let r = d.dispatch(&argv(&["binding", "revoke", "builtin.file:read"]), &me).await;
        assert!(!matches!(r, KjResult::Err(_)), "self-narrow must be allowed: {r:?}");
        let b = d.kernel().broker().binding(&ctx).await.expect("still bound");
        assert!(!b.allows_tool(&file, "read"), "self-narrow did not take effect");

        // Self-grant of admin → DENIED (no self-escalation).
        let r = d.dispatch(&argv(&["binding", "allow", "admin"]), &me).await;
        assert!(matches!(r, KjResult::Err(_)), "self-grant admin must be denied");

        // Touch ANOTHER context → DENIED for a non-admin.
        let r = d
            .dispatch(&argv(&["binding", "revoke", "builtin.file:read", &other.to_hex()]), &me)
            .await;
        assert!(matches!(r, KjResult::Err(_)), "cross-context write must be denied");
    }

    #[tokio::test]
    async fn admin_context_may_widen_and_target_others() {
        // A binding_admin context (director) may widen its own loadout and
        // write another context's — the "everything + manage others" path.
        let d = test_dispatcher().await;
        let admin_ctx = register_context(&d, Some("director"), None, PrincipalId::system());
        let target = register_context(&d, Some("managed"), None, PrincipalId::system());
        // Clear the broad test loadout so the admin grant + widening below are
        // the only grants in play (otherwise both start fully capable).
        d.kernel().broker().clear_binding(&admin_ctx).await.unwrap();
        d.kernel().broker().clear_binding(&target).await.unwrap();

        // Make admin_ctx an admin (privileged rc bootstrap).
        let rc = KjCaller {
            privileged: true,
            ..caller_with_context(admin_ctx)
        };
        let r = d.dispatch(&argv(&["binding", "allow", "admin"]), &rc).await;
        assert!(!matches!(r, KjResult::Err(_)), "rc admin grant failed: {r:?}");

        // Now act as the (non-privileged) admin context.
        let admin = performer_caller(&d, admin_ctx);

        // A model's admin context still needs a person for each widening
        // (kj/person.rs); what `admin` reaches is tested with that allow.
        // Widen self → allowed (admin).
        let r = d.dispatch_allowed(&argv(&["binding", "allow", "*"]), &admin, true).await;
        assert!(!matches!(r, KjResult::Err(_)), "admin self-widen failed: {r:?}");
        assert!(d.kernel().broker().binding(&admin_ctx).await.unwrap().all_instances);

        // Widen ANOTHER context → allowed (admin).
        let r = d
            .dispatch_allowed(&argv(&["binding", "allow", "builtin.file:read", &target.to_hex()]), &admin, true)
            .await;
        assert!(!matches!(r, KjResult::Err(_)), "admin cross-context write failed: {r:?}");
        assert!(
            d.kernel()
                .broker()
                .binding(&target)
                .await
                .unwrap()
                .allows_tool(&InstanceId::new("builtin.file"), "read")
        );
    }

    #[test]
    fn parse_capability_distinguishes_kinds() {
        assert_eq!(
            parse_capability("builtin.file").unwrap(),
            Capability::Instance(InstanceId::new("builtin.file"))
        );
        assert_eq!(
            parse_capability("builtin.file:read").unwrap(),
            Capability::Tool {
                instance: InstanceId::new("builtin.file"),
                tool: "read".into()
            }
        );
        assert_eq!(
            parse_capability("facade:shell").unwrap(),
            Capability::Facade("shell".into())
        );
        assert_eq!(parse_capability("admin").unwrap(), Capability::Admin);
        assert_eq!(parse_capability("drive").unwrap(), Capability::Drive);
        assert_eq!(parse_capability("fork").unwrap(), Capability::Fork);
        assert_eq!(parse_capability("drift").unwrap(), Capability::Drift);
        assert_eq!(parse_capability("transport").unwrap(), Capability::Transport);
        assert_eq!(parse_capability("cc").unwrap(), Capability::Cc);
        assert_eq!(cap_label(&Capability::Cc), "cc");
        assert_eq!(parse_capability("listen").unwrap(), Capability::Listen);
        assert_eq!(parse_capability("render").unwrap(), Capability::Render);
        assert_eq!(cap_label(&Capability::Listen), "listen");
        assert_eq!(cap_label(&Capability::Render), "render");
        assert_eq!(parse_capability("operator").unwrap(), Capability::Operator);
        assert_eq!(parse_capability("catalog").unwrap(), Capability::Catalog);
        assert_eq!(cap_label(&Capability::Catalog), "catalog");
        assert_eq!(parse_capability("editor").unwrap(), Capability::Editor);
        assert_eq!(parse_capability("context-servers").unwrap(), Capability::ContextServers);
        assert_eq!(cap_label(&Capability::ContextServers), "context-servers");
        assert!(parse_capability("").is_err());
        assert!(parse_capability("builtin.file:").is_err());
        assert!(parse_capability("facade:").is_err());
    }

    /// The music authorities are discoverable in `kj binding allow --help`.
    /// Falsified by a new token that the clap help text never names.
    #[test]
    fn music_authorities_appear_in_binding_help() {
        use clap::CommandFactory;
        let mut cmd = BindingArgs::command();
        let allow = cmd.find_subcommand_mut("allow").expect("allow subcommand");
        let help = allow.render_help().to_string();
        for token in ["listen", "render"] {
            assert!(help.split_whitespace().any(|word| word == token), "binding allow help lacks {token}:\n{help}");
        }
    }

    /// `kj binding allow`, `show`, and `revoke` round-trip the music
    /// authorities, and neither implies the other.
    #[tokio::test]
    async fn music_authorities_round_trip_through_binding_commands() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("music-bind"), None, PrincipalId::system());
        d.kernel().broker().clear_binding(&ctx).await.unwrap();
        let caller = KjCaller { privileged: true, ..caller_with_context(ctx) };

        for token in ["listen", "render"] {
            let r = d.dispatch(&argv(&["binding", "allow", token]), &caller).await;
            assert!(!matches!(r, KjResult::Err(_)), "allow {token} failed: {r:?}");
        }
        let b = d.kernel().broker().binding(&ctx).await.expect("bound");
        assert!(b.allows(&Capability::Listen) && b.allows(&Capability::Render));

        let show = d.dispatch(&argv(&["binding", "show"]), &caller).await;
        let KjResult::Ok { data: Some(data), message, .. } = &show else { panic!("expected show data: {show:?}") };
        let authorities: Vec<&str> = data["authorities"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(authorities.contains(&"listen") && authorities.contains(&"render"), "{authorities:?}");
        assert!(message.contains("listen") && message.contains("render"), "{message}");

        let r = d.dispatch(&argv(&["binding", "revoke", "listen"]), &caller).await;
        assert!(!matches!(r, KjResult::Err(_)), "revoke listen failed: {r:?}");
        let b = d.kernel().broker().binding(&ctx).await.expect("still bound");
        assert!(!b.allows(&Capability::Listen), "revoked listen is gone");
        assert!(b.allows(&Capability::Render), "render is untouched");
    }
}
