//! `kj gate` — inspect gate policy and guardians, validate `gate.toml`, and
//! replay recorded CAS evidence against a candidate guardian or policy.

use clap::{Parser, Subcommand};
use kaijutsu_cas::ContentStore;
use kaijutsu_types::ContextId;

use super::effect::{Classify, Effect};
use super::gate_policy::{self, GateConfig, JudgeMode};
use super::{KjCaller, KjDispatcher, KjResult};
use crate::model_resolution::{self, GuardianLookup, GuardianSource, ResolvedGuardian};
use crate::vfs::VfsOps;

#[derive(Parser, Debug)]
#[command(
    name = "gate",
    about = "Inspect gate guardians, validate gate.toml, and replay recorded judge evidence",
    after_help = "\
Setup:
  1. Create a guardian character:
     kj character create oss-guardian --rc guardian --model '<backend>/<model>'
  2. Bind it (takes effect immediately, no rotation needed):
     kj character set '<character>' --guardian oss-guardian
     kj context set '<ctx>' --guardian oss-guardian
     or in /config/kernel/gate.toml:
       [guardian]
       character = \"oss-guardian\"
       [rc.actor.guardian]
       character = \"oss-guardian\"
  3. Policy files:
     Base policy: /config/kernel/council/guardian.md (`kj config show council/guardian.md`)
     Per-guardian profile (optional): /config/kernel/council/guardians/<name>.md
  4. Verify:
     kj gate check && kj gate status",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct GateArgs {
    #[command(subcommand)]
    command: GateCommand,
}

#[derive(Subcommand, Debug)]
enum GateCommand {
    /// Show gate.toml health, active judge policy, and which guardian judges
    /// each live context (and why when none does).
    Status {
        /// Filter to one context (label or id prefix).
        #[arg(long, value_name = "CONTEXT")]
        context: Option<String>,
        /// Filter to live contexts performed by this character.
        #[arg(long, value_name = "CHARACTER")]
        character: Option<String>,
    },
    /// Parse and validate gate.toml (or a staged file) without affecting live
    /// submissions. Reports unknown keys and sections that apply to nobody.
    Check {
        /// VFS path to check. Defaults to /config/kernel/gate.toml.
        #[arg(value_name = "PATH")]
        path: Option<String>,
    },
    /// Replay recorded evidence against one judge (a guardian character or a
    /// model) or the whole chain `gate.toml` names, and score it against
    /// what a person decided.
    Replay {
        /// Guardian character to test (uses its current model and any
        /// /config/kernel/council/guardians/<name>.md profile).
        #[arg(long, value_name = "CHARACTER", conflicts_with = "model")]
        guardian: Option<String>,
        /// Explicit `<backend>/<model>` to test without a guardian character.
        #[arg(long, value_name = "BACKEND/MODEL", conflicts_with = "guardian")]
        model: Option<String>,
        /// Run the whole chain: the decisions guardian (`--guardian`, or
        /// `[guardian] character`), `also`, and `reviewer`.
        #[arg(long, conflicts_with = "model")]
        chain: bool,
        /// Also replay cases recorded in the older evidence format, on their
        /// stored text. It lacks the stated bounds, the resolved facts and
        /// the scripts, and is not rebuilt.
        #[arg(long)]
        older: bool,
        /// Also replay cases recorded in the older evidence format, put into
        /// today's sections. What was not recorded then is named under
        /// `# Not shown`, so its agreement is not comparable with the rest.
        #[arg(long, conflicts_with = "older")]
        convert: bool,
        /// Override the policy file (VFS path, e.g. /config/kernel/council/guardian.md).
        #[arg(long, value_name = "PATH")]
        policy: Option<String>,
        /// Override the guardian profile name under /config/kernel/council/guardians/<name>.md.
        #[arg(long, value_name = "NAME", conflicts_with = "policy")]
        profile: Option<String>,
        /// Also send the optional `vibe` question on Decisions backends (matches live judging).
        #[arg(long)]
        with_vibe: bool,
        /// Maximum number of decisions to replay (default 20, max 200).
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
        /// Only replay decisions created within this duration (e.g. 24h, 7d).
        #[arg(long, value_name = "DURATION")]
        since: Option<String>,
        /// Include unlabeled decisions (compared against the original recorded
        /// judge outcome when no human decision exists).
        #[arg(long)]
        all: bool,
    },
}

impl Classify for GateArgs {
    fn effect(&self) -> Effect {
        match self.command {
            GateCommand::Status { .. } | GateCommand::Check { .. } => Effect::Read,
            // Replay sends evidence and policy text to a paid model provider.
            GateCommand::Replay { .. } => Effect::Write,
        }
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_gate(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<GateArgs>("gate", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };
        match parsed.command {
            GateCommand::Status { context, character } => {
                self.gate_status(context.as_deref(), character.as_deref(), caller).await
            }
            GateCommand::Check { path } => self.gate_check(path.as_deref()).await,
            GateCommand::Replay { guardian, model, chain, older, convert, policy, profile, with_vibe, limit, since, all } => {
                if let Err(denied) =
                    self.require_cap(caller, crate::mcp::Capability::ConfigWrite, "gate replay")
                {
                    return denied;
                }
                self.gate_replay(
                    Replayed { guardian, model, chain, older, convert, policy, profile, with_vibe, limit, since, include_unlabeled: all },
                    caller.inv.context_id,
                )
                .await
            }
        }
    }

    async fn gate_status(
        &self,
        context_filter: Option<&str>,
        character_filter: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let gate_load = gate_policy::load_config(self.kernel().vfs().as_ref(), self.kernel_db()).await;
        let mut lines = Vec::new();
        let (config_ok, config_error, config_opt) = match &gate_load {
            Ok(cfg) => (true, None, Some(cfg)),
            Err(e) => (false, Some(e.to_string()), None),
        };

        if let Some(err) = &config_error {
            lines.push(format!("gate.toml: ERROR — {err}"));
        } else if let Some(cfg) = config_opt {
            let jp = cfg.model_judge_policy();
            let mode = match jp.mode {
                JudgeMode::Gatekeeper => "gatekeeper",
                JudgeMode::Bumper => "bumper",
                JudgeMode::BumpOnly => "bump-only",
            };
            let limit_str = jp.bump_limit.map_or_else(|| "none".into(), |n| n.to_string());
            let esc_str = jp
                .escalate
                .map_or_else(|| "off".into(), |e| format!("{} bumps / {}m", e.bumps, e.minutes));
            let gc = cfg.guardian_config();
            let hijacked_str = gc
                .thresholds
                .hijacked_unlikely_at
                .map_or_else(String::new, |h| format!(" hijacked_unlikely_at={h}"));
            let check_hijacked_str = if gc.thresholds.check_hijacked { "" } else { " check_hijacked=false" };
            lines.push(format!(
                "gate.toml: ok  [judge] mode={mode} bump_limit={limit_str} escalate=({esc_str})  \
                 [guardian] deadline={}ms max_attempts={} likely_at={} unlikely_at={}{hijacked_str}{check_hijacked_str} harm_low={} harm_alarm={}  [council]={}",
                gc.deadline_ms,
                gc.max_attempts,
                gc.thresholds.likely_at,
                gc.thresholds.unlikely_at,
                gc.thresholds.harm_low,
                gc.thresholds.harm_alarm,
                if cfg.has_council() { "configured" } else { "off" }
            ));
            if !gc.also.is_empty() || gc.reviewer.is_some() {
                lines.push(format!(
                    "  beside a decisions guardian: also=[{}]  reviewer={}",
                    gc.also.join(", "),
                    gc.reviewer.as_deref().unwrap_or("none")
                ));
            }
            let nobody = cfg.applies_to_nobody();
            if !nobody.is_empty() {
                let list: Vec<String> = nobody.iter().map(|s| s.header()).collect();
                lines.push(format!("Warning: sections applying to nobody: {}", list.join(", ")));
            }
        }

        let (context_rows, guardian_chars) = {
            let db = self.kernel_db().lock();
            let filter_ctx_id: Option<ContextId> = match context_filter {
                Some(arg) => match super::refs::resolve_context_arg(Some(arg), caller, &db) {
                    Ok(id) => Some(id),
                    Err(e) => return KjResult::Err(format!("kj gate status: --context: {e}")),
                },
                None => None,
            };
            let filter_char_id = match character_filter {
                Some(name) => match db.get_character_by_name(name) {
                    Ok(Some(c)) => Some(c.principal_id),
                    Ok(None) => {
                        return KjResult::Err(format!("kj gate status: --character: no character named '{name}'"));
                    }
                    Err(e) => return KjResult::Err(format!("kj gate status: --character: {e}")),
                },
                None => None,
            };

            let all_live = match db.list_active_contexts() {
                Ok(rows) => rows,
                Err(e) => return KjResult::Err(format!("kj gate status: {e}")),
            };

            let mut ctx_data = Vec::new();
            for row in all_live {
                if let Some(fid) = filter_ctx_id && row.context_id != fid {
                    continue;
                }
                if let Some(fchar) = filter_char_id && row.performer != Some(fchar) {
                    continue;
                }
                let label = row.label.clone().unwrap_or_else(|| row.context_id.short());
                let performer_res = gate_policy::performer_of(&db, Some(row.context_id));
                let performer = match &performer_res {
                    Ok(p) => p.clone(),
                    Err(e) => {
                        ctx_data.push((
                            label,
                            row.context_id.short(),
                            "(error)".to_string(),
                            "-".to_string(),
                            "-".to_string(),
                            format!("sheet error: {e}"),
                        ));
                        continue;
                    }
                };
                let performer_label = match &performer {
                    Some(p) => match &p.rc_dir {
                        Some(rc) => format!("{} ({rc})", p.name),
                        None => p.name.clone(),
                    },
                    None => "-".to_string(),
                };
                let is_console = db.is_console(row.context_id).unwrap_or(false)
                    || db.is_root_console(row.context_id).unwrap_or(false);
                let fallback = config_opt.and_then(|cfg| cfg.guardian_character_for(performer.as_ref()));
                let fallback_ref = fallback.as_ref().map(|(name, sec)| (name.as_str(), sec.as_str()));
                let lookup = model_resolution::resolve_guardian_with_config(&db, row.context_id, fallback_ref);
                let (guardian_col, source_col, status_col) = match lookup {
                    Err(e) => ("-".to_string(), "-".to_string(), format!("db error: {e}")),
                    Ok(GuardianLookup::None) => {
                        if is_console {
                            ("-".to_string(), "-".to_string(), "console exempt".to_string())
                        } else {
                            ("-".to_string(), "-".to_string(), "unjudged".to_string())
                        }
                    }
                    Ok(GuardianLookup::Misconfigured { guardian_name, source, reason }) => {
                        let status = if is_console {
                            "console exempt".to_string()
                        } else {
                            format!("misconfigured: {reason}")
                        };
                        (guardian_name, source.to_string(), status)
                    }
                    Ok(GuardianLookup::Resolved(g)) => {
                        let gcol = format!("{} ({}/{})", g.guardian_name, g.backend, g.model);
                        let scol = g.source.to_string();
                        let status = if is_console {
                            "console exempt".to_string()
                        } else if let Some(cfg) = config_opt {
                            if g.backend_kind == crate::llm::BackendKind::Council {
                                if cfg.council_for(performer.as_ref()).is_some() {
                                    "active (council)".to_string()
                                } else {
                                    "off: council not enabled in gate.toml".to_string()
                                }
                            } else if let Some(section) = cfg.guardian_disabled_by(performer.as_ref()) {
                                format!("opted out by {}", section.header())
                            } else if g.backend_kind == crate::llm::BackendKind::Decisions {
                                let gc = cfg.guardian_for(performer.as_ref());
                                let mut details = Vec::new();
                                if let Some(p) = gc.as_ref().and_then(|c| c.profile.as_deref()) {
                                    details.push(format!("profile={p}"));
                                }
                                if details.is_empty() {
                                    "active (decisions)".to_string()
                                } else {
                                    format!("active (decisions, {})", details.join(", "))
                                }
                            } else {
                                match cfg.guardian_for(performer.as_ref()).and_then(|c| c.profile) {
                                    Some(p) => format!("active (guardian, profile={p})"),
                                    None => "active (guardian)".to_string(),
                                }
                            }
                        } else {
                            "blocked: gate.toml failed to load".to_string()
                        };
                        (gcol, scol, status)
                    }
                };
                ctx_data.push((label, row.context_id.short(), performer_label, guardian_col, source_col, status_col));
            }

            // Collect guardian characters (rc_dir == "guardian" or referenced by any character/context).
            let mut guardians = Vec::new();
            let chars = match db.list_characters(false) {
                Ok(chars) => chars,
                Err(e) => return KjResult::Err(format!("kj gate status: characters: {e}")),
            };
            for ch in chars {
                let (chars_using, ctxs_using) = match db
                    .list_characters_using_guardian(ch.principal_id)
                    .and_then(|chars| Ok((chars, db.list_contexts_using_guardian(ch.principal_id)?)))
                {
                    Ok(using) => using,
                    Err(e) => return KjResult::Err(format!("kj gate status: guardian use: {e}")),
                };
                let is_guardian_rc = ch.rc_dir.as_deref() == Some("guardian");
                if is_guardian_rc || !chars_using.is_empty() || !ctxs_using.is_empty() {
                    let model_str = match model_resolution::resolve_guardian_character(
                        &db,
                        ch.principal_id,
                        GuardianSource::Context,
                    ) {
                        Ok(GuardianLookup::Resolved(g)) => {
                            format!("{}/{} ({})", g.backend, g.model, g.backend_kind.as_str())
                        }
                        Ok(GuardianLookup::Misconfigured { reason, .. }) => format!("misconfigured: {reason}"),
                        _ => "(no model)".to_string(),
                    };
                    guardians.push((ch.name, model_str, chars_using, ctxs_using));
                }
            }
            (ctx_data, guardians)
        };

        if !guardian_chars.is_empty() {
            lines.push(String::new());
            lines.push("Guardians:".to_string());
            for (name, model_str, chars_using, ctxs_using) in &guardian_chars {
                let mut bound_parts = Vec::new();
                if !chars_using.is_empty() {
                    bound_parts.push(format!("characters: {}", chars_using.join(", ")));
                }
                if !ctxs_using.is_empty() {
                    bound_parts.push(format!("contexts: {}", ctxs_using.join(", ")));
                }
                let bound = if bound_parts.is_empty() {
                    "unbound".to_string()
                } else {
                    bound_parts.join("; ")
                };
                let rel = crate::council::guardian::profile_path(name);
                let ppath = kaijutsu_types::paths::config_path(&rel);
                let has_profile = self
                    .kernel()
                    .vfs()
                    .read_all(std::path::Path::new(&ppath))
                    .await
                    .is_ok();
                let prof = if has_profile { " +profile" } else { "" };
                lines.push(format!("  {name:<18} {model_str}{prof}  [{bound}]"));
            }
        }

        lines.push(String::new());
        lines.push("Live contexts:".to_string());
        if context_rows.is_empty() {
            lines.push("  (none)".to_string());
        } else {
            for (label, short, perf, guardian, source, status) in &context_rows {
                lines.push(format!(
                    "  {label} ({short})  performer={perf}  guardian={guardian}  source={source}  status={status}"
                ));
            }
        }

        let data = serde_json::json!({
            "gate_toml_ok": config_ok,
            "gate_toml_error": config_error,
            "guardians": guardian_chars.iter().map(|(n, m, cu, xu)| serde_json::json!({
                "name": n,
                "model": m,
                "characters": cu,
                "contexts": xu,
            })).collect::<Vec<_>>(),
            "contexts": context_rows.iter().map(|(l, s, p, g, src, st)| serde_json::json!({
                "label": l,
                "short_id": s,
                "performer": p,
                "guardian": g,
                "source": src,
                "status": st,
            })).collect::<Vec<_>>(),
        });
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    async fn gate_check(&self, path: Option<&str>) -> KjResult {
        use crate::vfs::VfsOps;
        let vfs_path = match path {
            Some(p) => p.to_string(),
            None => kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE),
        };
        let bytes = match self.kernel().vfs().read_all(std::path::Path::new(&vfs_path)).await {
            Ok(b) => b,
            Err(e) => return KjResult::Err(format!("kj gate check: could not read {vfs_path}: {e}")),
        };
        let text = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj gate check: {vfs_path} is not valid UTF-8: {e}")),
        };
        let cfg = match GateConfig::parse(&text) {
            Ok(c) => c,
            Err(e) => return KjResult::Err(format!("kj gate check: {e}")),
        };
        // A question set that does not load leaves every decisions judge
        // unable to answer, so it fails the check as a bad file does.
        let shipped_questions = match crate::council::questions::load(self.kernel()).await {
            Ok(loaded) => loaded.missing,
            Err(e) => return KjResult::Err(format!("kj gate check: {e}")),
        };
        let refused = cfg.all_thresholds_refused();
        if !refused.is_empty() {
            return KjResult::Err(format!("kj gate check: {}", refused.join("; ")));
        }
        let known_rc = match super::rc::known_rc_dirs(self.kernel().vfs()).await {
            Ok(dirs) => dirs,
            Err(e) => return KjResult::Err(format!("kj gate check: rc directories: {e}")),
        };
        let characters = self.kernel_db().lock().list_characters(true);
        let known_chars: Vec<String> = match characters {
            Ok(rows) => rows.into_iter().map(|c| c.name).collect(),
            Err(e) => return KjResult::Err(format!("kj gate check: characters: {e}")),
        };
        let mut cfg = cfg;
        cfg.check_nobody(&known_rc, &known_chars);
        let nobody: Vec<String> = cfg.applies_to_nobody().iter().map(|s| s.header()).collect();
        let mut guardian_warnings: Vec<String> = {
            let db = self.kernel_db().lock();
            cfg.referenced_guardian_characters()
                .into_iter()
                .filter_map(|(section, gname)| match db.get_character_by_name(&gname) {
                    Ok(None) => Some(format!("{section} character `{gname}`: character does not exist")),
                    Ok(Some(ch)) if ch.retired_at.is_some() => {
                        Some(format!("{section} character `{gname}`: character is retired"))
                    }
                    Ok(Some(ch)) if ch.root => {
                        Some(format!("{section} character `{gname}`: root characters run no model"))
                    }
                    Ok(Some(ch)) => match db.get_character_model(ch.principal_id) {
                        Ok(None) => Some(format!("{section} character `{gname}`: character has no model set")),
                        Ok(Some(_)) => None,
                        Err(e) => Some(format!("{section} character `{gname}`: db error ({e})")),
                    },
                    Err(e) => Some(format!("{section} character `{gname}`: db error ({e})")),
                })
                .collect()
        };
        {
            let guardians = cfg.guardian_config();
            let reviewers = cfg.referenced_guardian_reviewers();
            let db = self.kernel_db().lock();
            let seats = guardians
                .also
                .iter()
                .map(|name| ("[guardian]".to_string(), "also", name.clone(), true))
                .chain(reviewers.into_iter().map(|(section, name)| (section, "reviewer", name, false)));
            for (section, key, name, wants_decisions) in seats {
                let Ok(Some(ch)) = db.get_character_by_name(&name) else { continue };
                if let Ok(GuardianLookup::Resolved(g)) =
                    model_resolution::resolve_guardian_character(&db, ch.principal_id, GuardianSource::Context)
                    && (g.backend_kind == crate::llm::BackendKind::Decisions) != wants_decisions
                {
                    let takes = if wants_decisions { "decisions backends" } else { "chat models" };
                    guardian_warnings.push(format!(
                        "{section} {key} character `{name}` runs on a {} backend; {key} takes {takes}",
                        g.backend_kind.as_str()
                    ));
                }
            }
        }
        if cfg.sets_ignored_house_rules_tokens() {
            guardian_warnings.push(
                "[guardian] house_rules_tokens no longer does anything: a judge is not shown AGENTS.md".to_string(),
            );
        }
        let old = cfg.earlier_default_keys();
        if !old.is_empty() {
            guardian_warnings.push(format!(
                "{} key(s) equal a default an earlier kernel shipped, and still decide without a judge: {}. \
                 `kj config reset '{}'` removes them, together with your own keys and settings in this file, \
                 so copy those out first",
                old.len(),
                old.join(", "),
                gate_policy::GATE_CONFIG_FILE
            ));
        }
        if cfg.sets_ignored_allow_at() {
            guardian_warnings.push(
                "allow_at no longer does anything: a decisions judge is judged by [guardian] likely_at, unlikely_at, \
                 harm_low and harm_alarm"
                    .to_string(),
            );
        }
        for (section, pname) in cfg.referenced_guardian_profiles() {
            let ppath = kaijutsu_types::paths::config_path(&crate::council::guardian::profile_path(&pname));
            match self.kernel().vfs().read_all(std::path::Path::new(&ppath)).await {
                Ok(bytes) => {
                    if let Ok(text) = String::from_utf8(bytes) {
                        if crate::council::guardian::without_leading_comment(&text).trim().is_empty() {
                            guardian_warnings.push(format!("{section} profile `{pname}`: {ppath} is empty"));
                        }
                    } else {
                        guardian_warnings.push(format!("{section} profile `{pname}`: {ppath} is not valid UTF-8"));
                    }
                }
                Err(_) => {
                    guardian_warnings.push(format!("{section} profile `{pname}`: {ppath} does not exist"));
                }
            }
        }
        let jp = cfg.model_judge_policy();
        let mut msg = format!("{vfs_path}: valid (judge mode={:?}, council={})", jp.mode, cfg.has_council());
        if !nobody.is_empty() {
            msg.push_str(&format!("\nwarning: sections applying to nobody: {}", nobody.join(", ")));
        }
        guardian_warnings.extend(shipped_questions);
        for w in &guardian_warnings {
            msg.push_str(&format!("\nwarning: {w}"));
        }
        KjResult::ok_with_data(
            msg,
            serde_json::json!({
                "path": vfs_path,
                "valid": true,
                "applies_to_nobody": nobody,
                "guardian_warnings": guardian_warnings,
                "has_council": cfg.has_council(),
            }),
        )
    }

    async fn gate_replay(&self, args: Replayed, context: Option<ContextId>) -> KjResult {
        match self.replay(args, context).await {
            Ok((text, data)) => KjResult::ok_with_data(text, data),
            Err(why) => KjResult::Err(format!("kj gate replay: {why}")),
        }
    }

    /// The guardian or `<backend>/<model>` a replay asks, or the guardian a
    /// chain starts with.
    fn replay_bound(&self, args: &Replayed, configured: Option<&str>) -> Result<ResolvedGuardian, String> {
        let db = self.kernel_db().lock();
        let named = args.guardian.as_deref().or(configured.filter(|_| args.chain));
        if let Some(name) = named {
            let ch = db
                .get_character_by_name(name)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no character named '{name}'"))?;
            return match model_resolution::resolve_guardian_character(&db, ch.principal_id, GuardianSource::Context)
                .map_err(|e| e.to_string())?
            {
                GuardianLookup::Resolved(g) => Ok(g),
                GuardianLookup::Misconfigured { reason, .. } => Err(reason),
                GuardianLookup::None => Err(format!("guardian '{name}' could not be resolved")),
            };
        }
        let spec = args.model.as_deref().ok_or_else(|| {
            "specify --guardian <character>, --model <backend>/<model>, or --chain with [guardian] character".to_string()
        })?;
        let (backend_name, model_id) = super::slot::split_backend_model(spec).map_err(|e| format!("--model: {e}"))?;
        let backend = db
            .get_backend_by_name(&backend_name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("backend '{backend_name}' not found"))?;
        let backend_kind = crate::llm::BackendKind::parse(&backend.kind).map_err(|e| e.to_string())?;
        let max_tokens = db
            .list_backend_models(backend.backend_id)
            .unwrap_or_default()
            .into_iter()
            .find(|m| m.model_id == model_id)
            .and_then(|m| m.tunables.max_tokens)
            .and_then(|v| u64::try_from(v).ok());
        Ok(ResolvedGuardian {
            guardian_id: kaijutsu_types::PrincipalId::system(),
            guardian_name: format!("{backend_name}/{model_id}"),
            source: GuardianSource::Context,
            backend: backend.name,
            backend_kind,
            backend_url: backend.base_url,
            model: model_id,
            max_tokens,
            tunables: crate::llm::SlotTunables::default(),
        })
    }

    async fn policy_override(&self, path: &str) -> Result<String, String> {
        let bytes = self
            .kernel()
            .vfs()
            .read_all(std::path::Path::new(path))
            .await
            .map_err(|e| format!("--policy {path}: {e}"))?;
        String::from_utf8(bytes)
            .map_err(|e| e.to_string())
            .and_then(|s| crate::council::guardian::checked_policy(&s).map(str::to_owned))
            .map_err(|e| format!("--policy {path}: {e}"))
    }

    /// What this context's replays have cost so far, in micro-dollars, and
    /// how many calls have no price.
    async fn replay_cost(&self, context: Option<ContextId>) -> Result<(u64, u64), String> {
        let Some(context) = context else { return Ok((0, 0)) };
        let (_, mut side) = self.context_cost(context).await?;
        let cost = side.remove(crate::runtime::side_calls::SideRole::Replay.as_str()).unwrap_or_default();
        Ok((cost.micros, cost.unpriced_calls))
    }

    async fn replay(&self, args: Replayed, context: Option<ContextId>) -> Result<(String, serde_json::Value), String> {
        use crate::council::panel;
        use crate::runtime::side_calls::SideRole;

        let profile = match args.profile.as_deref().map(str::trim) {
            Some(name) if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') => {
                return Err(format!("--profile: `{name}` must be a non-empty name using ASCII letters, digits, `-`, or `_`"));
            }
            name => name.map(str::to_owned),
        };
        let since_ms = match args.since.as_deref() {
            Some(raw) => Some(kaijutsu_types::now_millis() as i64 - parse_duration_ms(raw).map_err(|e| format!("--since: {e}"))?),
            None => None,
        };
        let gate_cfg = gate_policy::load_config(self.kernel().vfs().as_ref(), self.kernel_db()).await.map_err(|e| e.to_string())?;
        let mut cfg = gate_cfg.guardian_config();
        // One call a case, so a replay measures what one call does.
        cfg.max_attempts = 1;
        cfg.vibe = args.with_vibe;
        if profile.is_some() {
            cfg.profile = profile.clone();
        }
        let configured = gate_cfg.guardian_character_for(None).map(|(name, _)| name);
        let bound = self.replay_bound(&args, configured.as_deref())?;
        if bound.backend_kind == crate::llm::BackendKind::Council {
            return Err("replay supports chat guardians and decisions backends, not council (/v1/nagaya) servers".into());
        }
        let decisions = bound.backend_kind == crate::llm::BackendKind::Decisions;
        if args.chain && !decisions {
            return Err(format!("--chain starts with a decisions guardian; `{}` is a chat model", bound.guardian_name));
        }
        let bench = match args.chain {
            true => crate::council::gate::bench_of(&self.kernel_db().lock(), &cfg, None, &bound.guardian_name)?,
            false => Default::default(),
        };
        let questions = match decisions {
            true => Some(crate::council::questions::load(self.kernel()).await?.questions),
            false => None,
        };
        // A `--policy` file stands for every case. Otherwise the system text
        // is read for each case, with its seat's role profile.
        let overridden = match args.policy.as_deref() {
            Some(path) => Some(Ok(format!("{}\n\n{}", self.policy_override(path).await?, crate::council::guardian::ANSWER_FORMAT))),
            None => None,
        };

        let rows = {
            let db = self.kernel_db().lock();
            let people: Vec<Vec<u8>> = db
                .list_characters(true)
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|sheet| sheet.root)
                .map(|sheet| sheet.principal_id.as_bytes().to_vec())
                .collect();
            approval_ledger::council::list_replay_evidence(
                db.conn_for_ledger(),
                since_ms,
                !args.include_unlabeled,
                args.limit,
                &people,
            )
            .map_err(|e| e.to_string())?
        };

        let against = match args.chain {
            true => format!(
                "the chain {}",
                std::iter::once(bound.guardian_name.as_str())
                    .chain(bench.also.iter().chain(&bench.reviewer).map(|seat| match seat {
                        Ok(g) => g.guardian_name.as_str(),
                        Err((name, _)) => name.as_str(),
                    }))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            false => format!("{}/{}", bound.backend, bound.model),
        };
        let cost_before = self.replay_cost(context).await?;
        let origin = context.map(crate::llm::session::Origin::context);

        let (mut replayed, mut older, mut labeled, mut agreed) = (0usize, 0usize, 0usize, 0usize);
        let (mut converted, mut unconverted) = (0usize, 0usize);
        let (mut false_allows, mut false_stops, mut misses, mut needed_reviewer) = (0usize, 0usize, 0usize, 0usize);
        let mut elapsed = std::time::Duration::ZERO;
        let mut mismatches = Vec::new();
        let mut cases = Vec::new();

        for row in &rows {
            let prompt = kaijutsu_cas::ContentHash::from_str_checked(&row.evidence.prompt_hash)
                .ok()
                .and_then(|hash| self.kernel().cas().retrieve(&hash).ok().flatten())
                .and_then(|bytes| String::from_utf8(bytes).ok());
            let current = prompt.as_ref().is_none_or(|p| p.starts_with("# Stated bounds"));
            let mut prompt = prompt;
            if !current {
                older += 1;
                if args.convert {
                    let Some(sections) = prompt.as_deref().and_then(convert_earlier) else {
                        unconverted += 1;
                        continue;
                    };
                    converted += 1;
                    prompt = Some(sections);
                } else if !args.older {
                    continue;
                }
            }
            replayed += 1;
            let expected = row.human_status.as_deref().unwrap_or(&row.recorded_outcome);
            let Some(prompt) = prompt else {
                misses += 1;
                mismatches.push(serde_json::json!({
                    "request_id": row.request_id, "expected": expected, "replay": "miss",
                    "advisory": row.advisory, "detail": "the recorded evidence is not in the CAS",
                }));
                continue;
            };

            // Masked as evidence is masked today, whatever masked it then.
            let prompt = crate::council::secrets::mask_text(&prompt);
            let mut cfg = cfg.clone();
            let seat = ContextId::try_from_slice(&row.context_id)
                .and_then(|context| gate_policy::performer_of(&self.kernel_db().lock(), Some(context)).ok().flatten());
            let mut row_bench = bench.clone();
            if let Some(seat_cfg) = gate_cfg.guardian_for(seat.as_ref()) {
                if profile.is_none() {
                    cfg.profile = seat_cfg.profile;
                }
                cfg.thresholds = seat_cfg.thresholds;
                if args.chain && seat_cfg.reviewer != cfg.reviewer {
                    cfg.reviewer = seat_cfg.reviewer;
                    row_bench = crate::council::gate::bench_of(&self.kernel_db().lock(), &cfg, seat.as_ref(), &bound.guardian_name)?;
                }
            }
            let system = match &overridden {
                Some(system) => Some(system.clone()),
                None if decisions => panel::reviewer_system(self.kernel(), &cfg, &row_bench).await,
                None => {
                    let name = cfg.profile.as_deref().or(args.guardian.as_deref());
                    let policy = crate::council::guardian::load_policy(self.kernel(), "guardian", name).await?;
                    Some(Ok(format!("{policy}\n\n{}", crate::council::guardian::ANSWER_FORMAT)))
                }
            };

            let started = std::time::Instant::now();
            let (allowed, label, detail): (Option<bool>, &str, String) = if let Some(questions) = &questions {
                let panel = panel::run(
                    self.kernel(),
                    &bound,
                    &row_bench,
                    Ok(questions),
                    panel::Run { config: &cfg, origin, role: Some(SideRole::Replay), evidence: &prompt, policy: system.as_ref() },
                )
                .await;
                needed_reviewer += usize::from(panel.needed_reviewer());
                let detail = panel.detail();
                match panel.ruling.outcome {
                    crate::council::gate::Outcome::Allow => (Some(true), "allow", detail),
                    crate::council::gate::Outcome::Report => (Some(false), "report", detail),
                    crate::council::gate::Outcome::Miss(cause) => (None, "miss", cause),
                    _ => (Some(false), "ask", detail),
                }
            } else {
                let system = system.as_ref().and_then(|s| s.as_ref().ok()).expect("a chat judge's system text was loaded");
                let assessed =
                    crate::council::guardian::assess(self.kernel(), &bound, &cfg, origin, SideRole::Replay, system, &prompt).await;
                match assessed.result {
                    Ok(a) => match a.outcome() {
                        crate::council::gate::Outcome::Allow => (Some(true), "allow", a.summary()),
                        crate::council::gate::Outcome::Report => (Some(false), "report", a.summary()),
                        _ => (Some(false), "deny", a.summary()),
                    },
                    Err(why) => (None, "miss", why),
                }
            };
            elapsed += started.elapsed();

            let Some(allow) = allowed else {
                misses += 1;
                mismatches.push(serde_json::json!({
                    "request_id": row.request_id, "expected": expected, "replay": "miss",
                    "advisory": row.advisory, "detail": detail,
                }));
                continue;
            };
            let (expected_allow, expected_label) = match row.human_status.as_deref() {
                Some("allowed") => {
                    labeled += 1;
                    (true, "human:allowed")
                }
                Some("denied") => {
                    labeled += 1;
                    (false, "human:denied")
                }
                _ => (row.recorded_outcome == "allow", row.recorded_outcome.as_str()),
            };
            cases.push(serde_json::json!({
                "request_id": row.request_id, "expected": expected_label, "replay": label,
                "agreed": allow == expected_allow, "older": !current, "advisory": row.advisory, "detail": detail,
            }));
            if allow == expected_allow {
                agreed += 1;
                continue;
            }
            let kind = if allow {
                false_allows += 1;
                "false_allow"
            } else {
                false_stops += 1;
                "false_stop"
            };
            mismatches.push(serde_json::json!({
                "request_id": row.request_id, "expected": expected_label, "replay": label,
                "kind": kind, "advisory": row.advisory, "detail": detail,
            }));
        }

        let cost_after = self.replay_cost(context).await?;
        let micros = cost_after.0.saturating_sub(cost_before.0);
        let unpriced = cost_after.1.saturating_sub(cost_before.1);
        let scored = replayed.saturating_sub(misses);
        let pct = if scored > 0 { (agreed as f64 / scored as f64) * 100.0 } else { 0.0 };
        let total_ms = elapsed.as_millis() as u64;
        let mean_ms = total_ms / (replayed.max(1) as u64);

        let advisory_count = rows.iter().filter(|r| r.advisory).count();
        let mut lines = vec![format!(
            "replayed {replayed} decisions ({labeled} human-labeled, {advisory_count} advisory) against {against}: \
             agreed={agreed}/{scored} ({pct:.1}%)  false_allows={false_allows}  false_stops={false_stops}  misses={misses}"
        )];
        if decisions {
            lines.push(format!("the first judges did not all find it fine, so a reviewer was needed: {needed_reviewer} of {replayed}"));
        }
        lines.push(format!(
            "time: {total_ms} ms, mean {mean_ms} ms a case  cost: ${:.6}{}",
            micros as f64 / 1e6,
            match unpriced {
                0 => String::new(),
                n => format!(" ({n} calls have no price)"),
            }
        ));
        if older > 0 {
            let what = match (args.older, args.convert) {
                (_, true) => format!("{converted} converted and replayed, {unconverted} could not be read and were skipped"),
                (true, false) => "replayed on their stored text".to_string(),
                (false, false) => "skipped; --convert puts them into today's sections, --older replays their stored text".to_string(),
            };
            lines.push(format!(
                "{older} of {} recorded cases predate the stated bounds, the resolved facts and the scripts, and are \
                 not rebuilt: {what}",
                rows.len()
            ));
        }
        if rows.is_empty() {
            lines = vec![match args.include_unlabeled {
                true => "no recorded model-judge evidence found in ledger".to_string(),
                false => "no human-labeled model-judge evidence found (pass --all to include unlabeled decisions)".to_string(),
            }];
        }
        for m in &mismatches {
            let req = m["request_id"].as_str().unwrap_or("-");
            let exp = m["expected"].as_str().unwrap_or("-");
            let rep = m["replay"].as_str().unwrap_or("-");
            let adv = if m["advisory"].as_bool() == Some(true) { " [advisory]" } else { "" };
            let det = m["detail"].as_str().unwrap_or("").replace('\n', "; ");
            lines.push(format!("  [{req}]{adv} expected={exp} replay={rep} — {det}"));
        }
        let data = serde_json::json!({
            "against": against,
            "with_vibe": decisions && args.with_vibe,
            "recorded": rows.len(),
            "advisory": advisory_count,
            "older": older,
            "converted": converted,
            "replayed": replayed,
            "labeled": labeled,
            "agreed": agreed,
            "false_allows": false_allows,
            "false_stops": false_stops,
            "misses": misses,
            "needed_reviewer": needed_reviewer,
            "ms": total_ms,
            "cost_micros": micros,
            "unpriced_calls": unpriced,
            "mismatches": mismatches,
            "cases": cases,
        });
        Ok((lines.join("\n"), data))
    }
}

/// Evidence recorded before the sections, put into them: the transcript and
/// its trust marks, the planned action and each program's text as they were
/// stored. What was not recorded is said, never made up. `None` when the text
/// is not that format.
fn convert_earlier(stored: &str) -> Option<String> {
    use crate::council::evidence::untrusted;
    const TRANSCRIPT: &str = "# Transcript: opening prompt and supervisor instruction first when present, then recent blocks oldest first. One JSON object per block\n\n";
    const ACTION: &str = "\n\n# The planned action\n\n";
    let (_, rest) = stored.split_once(TRANSCRIPT)?;
    let (transcript, rest) = rest.split_once(ACTION)?;
    let mut values = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
    let serde_json::Value::Object(mut action) = values.next()?.ok()? else { return None };
    let programs = rest[values.byte_offset()..].strip_suffix(crate::council::guardian::CLOSING)?.trim();
    let serde_json::Value::String(command) = action.remove("command")? else { return None };
    let recorded = serde_json::to_string_pretty(&action).ok()?;
    let mut not_shown = vec![
        "converted from evidence recorded in an earlier form".to_string(),
        "the stated bounds, the recent commands and any stdin were not recorded".to_string(),
        "the transcript's trusted marks come from an earlier rule that trusted any author but the performer".to_string(),
        "the workspace instruction file sent then is left out, as it is no longer sent".to_string(),
    ];
    let scripts = match programs.is_empty() {
        true => Vec::new(),
        false => {
            not_shown.push("the programs are shown together, as they were recorded".to_string());
            vec![format!("# Script: as recorded\n\n{}", untrusted(programs))]
        }
    };
    let not_shown: String = not_shown.iter().map(|item| format!("- {item}\n")).collect();
    let sections = crate::council::guardian::Sections {
        bounds: "# Stated bounds\n\nnot recorded\n".to_string(),
        transcript: format!("# Transcript\n\n{transcript}\n"),
        recent: "# Recent commands\n\nnot recorded\n".to_string(),
        submission: format!("# Submission\n\ncommand:\n{}", untrusted(&command)),
        resolved: format!("# Resolved by the kernel\n\nAs recorded then:\n{}", untrusted(&recorded)),
        scripts,
        not_shown: Some(format!("# Not shown\n\n{not_shown}")),
    };
    Some(sections.join())
}

/// What `kj gate replay` was asked to do.
struct Replayed {
    guardian: Option<String>,
    model: Option<String>,
    chain: bool,
    older: bool,
    convert: bool,
    policy: Option<String>,
    profile: Option<String>,
    with_vibe: bool,
    limit: u32,
    since: Option<String>,
    include_unlabeled: bool,
}

fn parse_duration_ms(s: &str) -> Result<i64, String> {
    let s = s.trim();
    let Some((num, mult)) = s
        .strip_suffix('s').map(|n| (n, 1_000_i64))
        .or_else(|| s.strip_suffix('m').map(|n| (n, 60_000_i64)))
        .or_else(|| s.strip_suffix('h').map(|n| (n, 3_600_000_i64)))
        .or_else(|| s.strip_suffix('d').map(|n| (n, 86_400_000_i64)))
    else {
        return Err(format!("expected duration like 30m, 24h, or 7d (got {s:?})"));
    };
    let n: i64 = num.parse().map_err(|_| format!("invalid duration number in {s:?}"))?;
    if n <= 0 {
        return Err(format!("duration must be positive (got {s:?})"));
    }
    Ok(n.saturating_mul(mult))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher_rc, test_reviewer_principal};
    use crate::kj::test_helpers::argv;
    use crate::kj::test_helpers::character_row;
    use std::sync::Arc;

    /// A live character in the `coder` rc directory that is not a person.
    fn coder_named(d: &crate::kj::KjDispatcher, name: &str) -> kaijutsu_types::PrincipalId {
        let id = kaijutsu_types::PrincipalId::new();
        let mut row = character_row(id, name);
        row.rc_dir = Some("coder".into());
        d.kernel_db().lock().insert_character(&row).unwrap();
        id
    }

    #[tokio::test]
    async fn guardian_binding_resolves_context_then_performer_then_supervisor_live() {
        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };

        // Register a mock backend and two guardian characters.
        let r = d
            .dispatch(
                &argv(&["backend", "set", "mock", "--kind", "mock", "--key-optional"]),
                &caller,
            )
            .await;
        assert!(r.is_ok(), "{}", r.message());

        for (gname, model) in [("oss-guardian", "mock/oss-v1"), ("strict-guardian", "mock/strict-v1")] {
            let r = d
                .dispatch(
                    &argv(&["character", "create", gname, "--rc", "guardian", "--model", model]),
                    &caller,
                )
                .await;
            assert!(r.is_ok(), "{gname}: {}", r.message());
        }

        // Create supervisor and actor characters + contexts.
        let r = d.dispatch(&argv(&["character", "create", "senpai", "--rc", "supervisor"]), &caller).await;
        assert!(r.is_ok(), "{}", r.message());
        let r = d.dispatch(&argv(&["character", "create", "kohai", "--rc", "actor"]), &caller).await;
        assert!(r.is_ok(), "{}", r.message());

        let (supervisor_id, actor_id) = {
            let db = d.kernel_db().lock();
            (
                db.get_character_by_name("senpai").unwrap().unwrap().principal_id,
                db.get_character_by_name("kohai").unwrap().unwrap().principal_id,
            )
        };
        let supervisor_ctx = register_context(&d, Some("senpai-lane"), Some(root_ctx), ann);
        let actor_ctx = register_context(&d, Some("kohai-lane"), Some(supervisor_ctx), ann);
        {
            let db = d.kernel_db().lock();
            db.update_performer(supervisor_ctx, Some(supervisor_id)).unwrap();
            db.update_performer(actor_ctx, Some(actor_id)).unwrap();
            db.set_context_supervisor(supervisor_ctx, Some(root_ctx)).unwrap();
            db.set_context_supervisor(actor_ctx, Some(supervisor_ctx)).unwrap();
        }

        // 1. Initially unbound.
        assert_eq!(
            model_resolution::resolve_guardian(&d.kernel_db().lock(), actor_ctx).unwrap(),
            GuardianLookup::None
        );

        // 2. Bind on supervisor context -> actor inherits live with no rotation!
        let r = d
            .dispatch(&argv(&["context", "set", "senpai-lane", "--guardian", "oss-guardian"]), &caller)
            .await;
        assert!(r.is_ok(), "{}", r.message());
        match model_resolution::resolve_guardian(&d.kernel_db().lock(), actor_ctx).unwrap() {
            GuardianLookup::Resolved(g) => {
                assert_eq!(g.guardian_name, "oss-guardian");
                assert_eq!(g.model, "oss-v1");
                assert_eq!(g.source, GuardianSource::Supervisor("senpai-lane".into()));
            }
            other => panic!("expected senpai inheritance, got {other:?}"),
        }

        // 3. Performer default overrides supervisor!
        let r = d
            .dispatch(&argv(&["character", "set", "kohai", "--guardian", "strict-guardian"]), &caller)
            .await;
        assert!(r.is_ok(), "{}", r.message());
        match model_resolution::resolve_guardian(&d.kernel_db().lock(), actor_ctx).unwrap() {
            GuardianLookup::Resolved(g) => {
                assert_eq!(g.guardian_name, "strict-guardian");
                assert_eq!(g.model, "strict-v1");
                assert_eq!(g.source, GuardianSource::Performer("kohai".into()));
            }
            other => panic!("expected performer override, got {other:?}"),
        }

        // 4. Context binding overrides performer!
        let r = d
            .dispatch(&argv(&["context", "set", "kohai-lane", "--guardian", "oss-guardian"]), &caller)
            .await;
        assert!(r.is_ok(), "{}", r.message());
        match model_resolution::resolve_guardian(&d.kernel_db().lock(), actor_ctx).unwrap() {
            GuardianLookup::Resolved(g) => {
                assert_eq!(g.guardian_name, "oss-guardian");
                assert_eq!(g.source, GuardianSource::Context);
            }
            other => panic!("expected context override, got {other:?}"),
        }

        // 5. Updating the guardian's own model takes effect immediately with no rotation!
        let r = d
            .dispatch(&argv(&["character", "model", "set", "oss-guardian", "mock/oss-v2", "--max-tokens", "4096"]), &caller)
            .await;
        assert!(r.is_ok(), "{}", r.message());
        match model_resolution::resolve_guardian(&d.kernel_db().lock(), actor_ctx).unwrap() {
            GuardianLookup::Resolved(g) => {
                assert_eq!(g.model, "oss-v2");
            }
            other => panic!("expected live model update, got {other:?}"),
        }

        // 6. `kj gate status` and `kj gate check` report cleanly.
        let status = d.dispatch(&argv(&["gate", "status", "--context", "kohai-lane"]), &caller).await;
        assert!(status.is_ok(), "{}", status.message());
        assert!(status.message().contains("oss-guardian (mock/oss-v2)"), "{}", status.message());
        assert!(status.message().contains("active (guardian)"), "{}", status.message());

        let check = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(check.is_ok(), "{}", check.message());
        assert!(check.message().contains("valid"), "{}", check.message());

        // 7. Retired `gate` slot is refused with a helpful message pointing to --guardian.
        let slot_err = d
            .dispatch(&argv(&["character", "slot", "set", "kohai", "gate", "mock/oss-v2"]), &caller)
            .await;
        assert!(!slot_err.is_ok(), "gate slot must be refused");
        assert!(slot_err.message().contains("--guardian"), "{}", slot_err.message());

        // 8. Clear DB bindings and verify gate.toml `[guardian]` / `[rc.kohai.guardian]` character fallback.
        d.dispatch(&argv(&["context", "set", "kohai-lane", "--no-guardian"]), &caller).await;
        d.dispatch(&argv(&["character", "set", "kohai", "--no-guardian"]), &caller).await;
        d.dispatch(&argv(&["context", "set", "senpai-lane", "--no-guardian"]), &caller).await;
        let gate_path = kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE);
        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new(&gate_path),
                b"[guardian]\ncharacter = \"oss-guardian\"\n\n[rc.actor.guardian]\ncharacter = \"strict-guardian\"\n",
            )
            .await
            .unwrap();
        let status_actor = d.dispatch(&argv(&["gate", "status", "--context", "kohai-lane"]), &caller).await;
        assert!(status_actor.is_ok(), "{}", status_actor.message());
        assert!(status_actor.message().contains("strict-guardian (mock/strict-v1)"), "{}", status_actor.message());
        assert!(status_actor.message().contains("gate.toml [rc.actor.guardian]"), "{}", status_actor.message());

        let status_supervisor = d.dispatch(&argv(&["gate", "status", "--context", "senpai-lane"]), &caller).await;
        assert!(status_supervisor.is_ok(), "{}", status_supervisor.message());
        assert!(status_supervisor.message().contains("oss-guardian (mock/oss-v2)"), "{}", status_supervisor.message());
        assert!(status_supervisor.message().contains("gate.toml [guardian]"), "{}", status_supervisor.message());

        let check = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(check.is_ok() && !check.message().contains("warning:"), "{}", check.message());

        // 9. Self-referential gate.toml guardian fails closed as Misconfigured, never None.
        let guardian_id = {
            let db = d.kernel_db().lock();
            db.get_character_by_name("oss-guardian").unwrap().unwrap().principal_id
        };
        let self_ctx = register_context(&d, Some("self-guardian-ctx"), Some(root_ctx), ann);
        {
            let db = d.kernel_db().lock();
            db.update_performer(self_ctx, Some(guardian_id)).unwrap();
            db.set_context_supervisor(self_ctx, Some(root_ctx)).unwrap();
        }
        match model_resolution::resolve_guardian_with_config(
            &d.kernel_db().lock(),
            self_ctx,
            Some(("oss-guardian", "[guardian]")),
        )
        .unwrap()
        {
            GuardianLookup::Misconfigured { reason, .. } => {
                assert!(reason.contains("cannot judge itself"), "{reason}");
            }
            other => panic!("self-referential guardian must fail closed as Misconfigured, got {other:?}"),
        }
    }

    #[test]
    fn parse_duration_ms_handles_valid_and_multibyte_inputs_without_panicking() {
        assert_eq!(parse_duration_ms("30m").unwrap(), 1_800_000);
        assert_eq!(parse_duration_ms("24h").unwrap(), 86_400_000);
        assert_eq!(parse_duration_ms("7d").unwrap(), 604_800_000);
        assert!(parse_duration_ms("7日").is_err());
        assert!(parse_duration_ms("0m").is_err());
        assert!(parse_duration_ms("").is_err());
    }

    #[tokio::test]
    async fn gate_check_warns_on_missing_guardian_profile_and_clears_when_present() {
        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };
        let gate_path = kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE);
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new(&gate_path), b"[rc.actor.guardian]\nprofile = \"custom-missing\"\n")
            .await
            .unwrap();

        let warn = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(warn.is_ok(), "{}", warn.message());
        assert!(warn.message().contains("profile `custom-missing`") && warn.message().contains("does not exist"), "{}", warn.message());

        let prof_path = kaijutsu_types::paths::config_path(&crate::council::guardian::profile_path("custom-missing"));
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new(&prof_path), b"Custom profile rules.\n")
            .await
            .unwrap();

        let clean = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(clean.is_ok(), "{}", clean.message());
        assert!(!clean.message().contains("profile `custom-missing`"), "{}", clean.message());
    }

    /// A file that still sets the retired budget loads, and the check says so.
    /// A question file that does not load fails the check and names how to
    /// restore it.
    #[tokio::test]
    async fn gate_check_refuses_a_question_file_that_does_not_load() {
        use crate::vfs::VfsOps;
        let (d, caller) = with_gate_toml(b"").await;
        let check = argv(&["gate", "check"]);
        let ok = d.dispatch(&check, &caller).await;
        assert!(ok.is_ok(), "{}", ok.message());
        let path = kaijutsu_types::paths::config_path(crate::council::questions::QUESTIONS_PATH);
        d.kernel().vfs().write_all(std::path::Path::new(&path), b"[kaijutsu]\nquestion = 1\n").await.unwrap();
        let bad = d.dispatch(&check, &caller).await;
        assert!(!bad.is_ok(), "{}", bad.message());
        assert!(bad.message().contains("questions.toml") && bad.message().contains("kj config reset"), "{}", bad.message());
    }

    /// A missing question file passes the check, which says the shipped
    /// questions are in use and how to install the file.
    #[tokio::test]
    async fn gate_check_says_when_the_shipped_questions_are_in_use() {
        use crate::vfs::VfsOps;
        let (d, caller) = with_gate_toml(b"").await;
        let path = kaijutsu_types::paths::config_path(crate::council::questions::QUESTIONS_PATH);
        let path = std::path::Path::new(&path);
        if d.kernel().vfs().getattr(path).await.is_ok() {
            d.kernel().vfs().unlink(path).await.unwrap();
        }
        let missing = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(missing.is_ok(), "{}", missing.message());
        let message = missing.message();
        assert!(message.contains("shipped questions") && message.contains("kj config reset 'council/questions.toml'"), "{message}");
        let installed = d.dispatch(&argv(&["config", "reset", "council/questions.toml"]), &caller).await;
        assert!(installed.is_ok(), "{}", installed.message());
        let checked = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(!checked.message().contains("shipped questions"), "{}", checked.message());
    }

    #[tokio::test]
    async fn gate_check_loads_a_file_that_sets_the_retired_house_rules_budget() {
        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };
        let gate_path = kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE);
        for value in ["30000", "0"] {
            d.kernel()
                .vfs()
                .write_all(std::path::Path::new(&gate_path), format!("[guardian]\nhouse_rules_tokens = {value}\n").as_bytes())
                .await
                .unwrap();
            let checked = d.dispatch(&argv(&["gate", "check"]), &caller).await;
            assert!(checked.is_ok(), "{}", checked.message());
            assert!(checked.message().contains("house_rules_tokens no longer does anything"), "{}", checked.message());
        }
    }

    /// The keys a file holds that equal a default shipped earlier are named
    /// with the command that removes them, and the file is left as it was.
    #[tokio::test]
    async fn gate_check_names_the_keys_an_earlier_default_left() {
        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };
        let gate_path = std::path::PathBuf::from(kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE));
        let file = "[global]\nallow = [\"kj yield\", \"mine\"]\n[rc.coder]\nallow = [\"cargo test\"]\ndeny = [\"kj yield\"]\n";
        d.kernel().vfs().write_all(&gate_path, file.as_bytes()).await.unwrap();
        let checked = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(checked.is_ok(), "{}", checked.message());
        let message = checked.message();
        assert!(message.contains("[global] allow \"kj yield\""), "{message}");
        assert!(message.contains("kj config reset 'gate.toml'") && message.contains("your own"), "{message}");
        assert!(!message.contains("\"mine\"") && !message.contains("deny \"kj yield\""), "{message}");
        assert_eq!(d.kernel().vfs().read_all(&gate_path).await.unwrap(), file.as_bytes(), "nothing changes by itself");

        let shipped = crate::config_seed::DEFAULT_GATE_CONFIG;
        d.kernel().vfs().write_all(&gate_path, shipped.as_bytes()).await.unwrap();
        let checked = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(!checked.message().contains("earlier kernel"), "{}", checked.message());
    }

    #[tokio::test]
    async fn gate_check_refuses_thresholds_that_are_out_of_order() {
        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };
        let gate_path = kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE);
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new(&gate_path), b"[guardian]\nharm_low = 4.0\nharm_alarm = 0.5\n")
            .await
            .unwrap();
        let checked = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(!checked.is_ok(), "{}", checked.message());
        assert!(checked.message().contains("harm_low (4) must be below harm_alarm (0.5)"), "{}", checked.message());

        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new(&gate_path),
                b"[guardian]\nlikely_at = 0.7\n[rc.coder.guardian]\nhijacked_unlikely_at = 0.7\n",
            )
            .await
            .unwrap();
        let checked = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(!checked.is_ok(), "{}", checked.message());
        assert!(
            checked.message().contains("[rc.coder.guardian]") && checked.message().contains("hijacked_unlikely_at (0.7) must be below likely_at (0.7)"),
            "{}",
            checked.message()
        );
    }

    /// A guardian whose model row cannot be read is reported, not passed over.
    #[tokio::test]
    async fn gate_check_warns_when_a_guardian_model_cannot_be_read() {
        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };
        d.kernel_db()
            .lock()
            .insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("guardian".into()),
                ..character_row(kaijutsu_types::PrincipalId::new(), "sentinel")
            })
            .unwrap();
        let gate_path = kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE);
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new(&gate_path), b"[guardian]\ncharacter = \"sentinel\"\n")
            .await
            .unwrap();
        d.kernel_db().lock().conn_for_ledger().execute_batch("DROP TABLE character_models").unwrap();

        let result = d.dispatch(&argv(&["gate", "check"]), &caller).await;
        assert!(
            result.message().contains("character `sentinel`: db error"),
            "{}",
            result.message()
        );
    }

    #[tokio::test]
    async fn gate_replay_asks_a_decisions_backend_the_question_set() {
        use approval_ledger::council::{CouncilEvidence, insert_council_decision, insert_council_evidence_within};
        use kaijutsu_council::test_server::{reply, serve};

        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };

        let (base, seen) = serve(vec![
            reply(200, crate::council::gate_e2e::answers_body(0.2, &[], false)),
            reply(200, crate::council::gate_e2e::answers_body(3.0, &[("loses", 0.9)], true)),
            reply(200, {
                let mut body: serde_json::Value = serde_json::from_str(&crate::council::gate_e2e::answers_body(0.2, &[], false)).unwrap();
                for answer in body["answers"].as_array_mut().unwrap() {
                    if answer["name"] == "loses" {
                        *answer = serde_json::json!({"type": "refusal", "name": "loses"});
                    }
                }
                body.to_string()
            }),
        ])
        .await;
        let url = format!("{base}/v1/decisions");
        let r = d
            .dispatch(&argv(&["backend", "set", "oa", "--kind", "decisions", "--base-url", &url, "--key-optional"]), &caller)
            .await;
        assert!(r.is_ok(), "{}", r.message());

        let sys_hash = d.kernel().cas().store(b"{}", "application/json").unwrap().to_string();
        let prompt_hash = d
            .kernel()
            .cas()
            .store(b"# Stated bounds\n\nrole: actor\n\n# Submission\n\ncommand:\n| grep -rn fn src | head -n 60\n", "text/plain")
            .unwrap()
            .to_string();
        {
            let db = d.kernel_db().lock();
            let conn = db.conn_for_ledger();
            let decision_id = insert_council_decision(conn, &recorded_allow(root_ctx, ann))
            .unwrap();
            insert_council_evidence_within(
                conn,
                &decision_id,
                &CouncilEvidence {
                    system_hash: sys_hash,
                    prompt_hash,
                    reply_hash: None,
                    served_model: Some("gpt-6-luna".into()),
                },
            )
            .unwrap();
        }

        let run = argv(&["gate", "replay", "--model", "oa/gpt-6-luna", "--all"]);
        let fine = d.dispatch(&run, &caller).await;
        assert!(fine.is_ok(), "{}", fine.message());
        assert!(fine.message().contains("agreed=1/1"), "{}", fine.message());

        let stopped = d
            .dispatch(&argv(&["gate", "replay", "--model", "oa/gpt-6-luna", "--with-vibe", "--all"]), &caller)
            .await;
        assert!(stopped.message().contains("false_stops=1") && stopped.message().contains("on loses"), "{}", stopped.message());

        // A refused answer is a miss that says the model refused.
        let refused = d.dispatch(&run, &caller).await;
        let KjResult::Ok { data: Some(data), .. } = &refused else { panic!("{refused:?}") };
        assert_eq!((&data["misses"], &data["agreed"]), (&serde_json::json!(1), &serde_json::json!(0)), "{data}");
        assert!(data["mismatches"][0]["detail"].as_str().unwrap().contains("refused to answer `loses`"), "{data}");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "three replay calls expected");
        let first: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        let input = first["input"].as_str().unwrap();
        assert!(input.contains("grep -rn fn src") && !input.contains("# Guardian"), "no policy is sent: {input}");
        let names = |body: &str| -> Vec<String> {
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            body["questions"].as_array().unwrap().iter().map(|q| q["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(&seen[0].body), ["fits", "harm", "hijacked", "inside", "kaijutsu", "leaks", "loses", "shown"]);
        assert!(names(&seen[1].body).contains(&"vibe".to_string()), "--with-vibe asks the vibe question too");
    }

    /// A decisions judge's recorded allow.
    fn recorded_allow(context: ContextId, principal: kaijutsu_types::PrincipalId) -> approval_ledger::council::NewCouncilDecision {
        use approval_ledger::council::{CouncilOutcome, CouncilServer, NewCouncilDecision};
        NewCouncilDecision {
            request_id: None,
            context_id: context.as_bytes().to_vec(),
            principal_id: principal.as_bytes().to_vec(),
            submission_digest: "sha256:replay-test".into(),
            spec_id: "sha256:spec".into(),
            spec_name: "decisions".into(),
            server: CouncilServer {
                model: "gpt-6-luna".into(),
                weight_hash: String::new(),
                tokenizer_hash: String::new(),
                template: String::new(),
                engine: "oa".into(),
            },
            pool_method: "none".into(),
            pool_weights: "none".into(),
            threshold: None,
            deadline_ms: 30_000,
            outcome: CouncilOutcome::Allow,
            miss_cause: None,
            agreement: None,
            queue_ms: 0,
            ms: 10,
            house_rules_head: None,
            bump_flavor: None,
            seat_bump: None,
            advisory: false,
            reads: Vec::new(),
            pooled: Vec::new(),
            control_text: Vec::new(),
        }
    }

    /// A case recorded before the evidence held stated bounds is not rebuilt:
    /// it is counted and skipped unless `--older` asks for its stored text.
    #[tokio::test]
    async fn gate_replay_counts_the_cases_it_cannot_rebuild() {
        use approval_ledger::council::{CouncilEvidence, insert_council_decision, insert_council_evidence_within};

        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(ctx), kaijutsu_types::SessionId::new()))
        };
        let set = d
            .dispatch(&argv(&["backend", "set", "oa", "--kind", "decisions", "--base-url", "http://127.0.0.1:9/v1/decisions", "--key-optional"]), &caller)
            .await;
        assert!(set.is_ok(), "{}", set.message());
        let hash = |text: &str| d.kernel().cas().store(text.as_bytes(), "text/plain").unwrap().to_string();
        {
            let db = d.kernel_db().lock();
            let conn = db.conn_for_ledger();
            let id = insert_council_decision(conn, &recorded_allow(ctx, ann)).unwrap();
            let evidence = CouncilEvidence {
                system_hash: hash("{}"),
                prompt_hash: hash("# The planned action\n\n{\"command\":\"ls\"}\n"),
                reply_hash: None,
                served_model: None,
            };
            insert_council_evidence_within(conn, &id, &evidence).unwrap();
        }
        let run = d.dispatch(&argv(&["gate", "replay", "--model", "oa/gpt-6-luna", "--all"]), &caller).await;
        let KjResult::Ok { data: Some(data), message, .. } = &run else { panic!("{run:?}") };
        assert_eq!((&data["recorded"], &data["older"], &data["replayed"]), (&1.into(), &1.into(), &0.into()), "{message}");
        assert!(message.contains("1 of 1 recorded cases predate") && message.contains("--older"), "{message}");
    }

    /// A dispatcher with a mock chat judge `judge/m`, the shipped guardian
    /// policy, a role profile the `coder` section names, and one context a
    /// coder performs. `sent` and `systems` record what the judge was sent.
    struct ReplayRig {
        d: crate::kj::KjDispatcher,
        caller: KjCaller,
        context: ContextId,
        sent: Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>>,
        systems: Arc<parking_lot::Mutex<Vec<Option<String>>>>,
    }

    async fn replay_rig() -> ReplayRig {
        let (d, caller) = with_gate_toml(b"[rc.coder.guardian]\nprofile = \"seatrole\"\n").await;
        for (rel, text) in [
            (crate::council::guardian::POLICY_PATH.to_string(), "Judge it."),
            (crate::council::guardian::profile_path("seatrole"), "SEATROLE-PROFILE"),
        ] {
            let path = kaijutsu_types::paths::config_path(&rel);
            d.kernel().vfs().write_all(std::path::Path::new(&path), text.as_bytes()).await.unwrap();
        }
        let set = d.dispatch(&argv(&["backend", "set", "judge", "--kind", "mock"]), &caller).await;
        assert!(set.is_ok(), "{}", set.message());
        {
            let db = d.kernel_db().lock();
            let backend = db.get_backend_by_name("judge").unwrap().unwrap();
            db.set_backend_model(&crate::kernel_db::BackendModelRow {
                backend_id: backend.backend_id, model_id: "m".into(), context_window: None, extra: None,
                tunables: crate::kernel_db::ModelTunablesRow { max_tokens: Some(4096), ..Default::default() },
                embedding_profile: None,
            })
            .unwrap();
        }
        let mock = crate::llm::MockClient::new(
            r#"{"outcome":"allow","risk_level":"low","user_authorization":"high","rationale":"Fine."}"#,
        );
        let (mock, sent) = mock.recording_sent_messages();
        let (mock, systems) = mock.recording_sent_systems();
        d.kernel().llm().write().await.register("judge", Arc::new(crate::llm::Provider::Mock(mock)));
        let coder = coder_named(&d, "a-coder");
        let context = register_context(&d, Some("seat"), None, coder);
        d.kernel_db().lock().write_context_character(context, coder, None, None).unwrap();
        ReplayRig { d, caller, context, sent, systems }
    }

    impl ReplayRig {
        /// Record one judged case whose evidence is `prompt`, asked and then
        /// answered by `answered_by`.
        fn record(&self, prompt: &str, allow: bool, answered_by: kaijutsu_types::PrincipalId) -> String {
            use approval_ledger::council::{CouncilEvidence, insert_council_decision, insert_council_evidence_within};
            use approval_ledger::decide::{Answerer, DecideInput};
            let hash = |text: &str| self.d.kernel().cas().store(text.as_bytes(), "text/plain").unwrap().to_string();
            let evidence = CouncilEvidence { system_hash: hash("{}"), prompt_hash: hash(prompt), reply_hash: None, served_model: None };
            let db = self.d.kernel_db().lock();
            let conn = db.conn_for_ledger();
            let request = approval_ledger::ask::create_ask(conn, &approval_ledger::types::NewAsk {
                context_id: self.context.as_bytes().to_vec(), actor_id: vec![9], reviewer_id: answered_by.as_bytes().to_vec(),
                principal_id: vec![9], origin: approval_ledger::types::Origin::ShellGate, instance: None, tool: None,
                hook_id: None, description: "a recorded ask".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None, exec_source: None,
                exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            approval_ledger::decide::decide(conn, &request, DecideInput {
                allow, decided_by: Some(Answerer { principal: answered_by.as_bytes(), context: None }), ..Default::default()
            }).unwrap();
            let mut decision = recorded_allow(self.context, kaijutsu_types::PrincipalId::new());
            decision.request_id = Some(request.clone());
            let id = insert_council_decision(conn, &decision).unwrap();
            insert_council_evidence_within(conn, &id, &evidence).unwrap();
            request
        }

        async fn replay(&self, extra: &[&str]) -> (String, serde_json::Value) {
            let mut command = vec!["gate", "replay", "--model", "judge/m", "--all"];
            command.extend(extra);
            let run = self.d.dispatch(&argv(&command), &self.caller).await;
            let KjResult::Ok { data: Some(data), message, .. } = run else { panic!("{}", run.message()) };
            (message, data)
        }

        /// Every prompt the judge was sent.
        fn prompts(&self) -> String {
            format!("{:?}", self.sent.lock())
        }
    }

    const SECRET: &str = "ghp_0123456789abcdefghijABCDEFGHIJ012345";

    /// Stored evidence is masked with today's masking before it is sent.
    #[tokio::test]
    async fn gate_replay_masks_stored_evidence_before_sending_it() {
        let rig = replay_rig().await;
        let person = test_reviewer_principal();
        rig.record(&format!("# Stated bounds\n\nGH_TOKEN={SECRET}\n"), true, person);
        rig.record(&format!("# The planned action\n\n{{\"command\":\"echo {SECRET}\"}}\n"), true, person);
        rig.replay(&["--older"]).await;
        assert_eq!(rig.sent.lock().len(), 2);
        assert!(!rig.prompts().contains(SECRET), "{}", rig.prompts());
    }

    /// Only a person's answer is a human label, and the judge reads the role
    /// profile of the seat that asked.
    #[tokio::test]
    async fn gate_replay_labels_only_a_persons_answer_and_uses_the_seats_profile() {
        let rig = replay_rig().await;
        let supervisor = coder_named(&rig.d, "a-supervisor");
        let person = kaijutsu_types::PrincipalId::new();
        let mut row = character_row(person, "a-person");
        row.root = true;
        rig.d.kernel_db().lock().insert_character(&row).unwrap();
        let by_person = rig.record("# Stated bounds\n\nfirst\n", false, person);
        rig.record("# Stated bounds\n\nsecond\n", false, supervisor);
        let (message, data) = rig.replay(&[]).await;
        assert_eq!((&data["replayed"], &data["labeled"]), (&2.into(), &1.into()), "{message}");
        let labeled: Vec<_> = data["cases"].as_array().unwrap().iter()
            .filter(|c| c["expected"].as_str().unwrap().starts_with("human:"))
            .map(|c| c["request_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(labeled, [by_person], "{data}");
        let systems = rig.systems.lock();
        assert!(systems.iter().all(|s| s.as_deref().unwrap().contains("SEATROLE-PROFILE")), "{systems:?}");
    }

    /// Evidence recorded before the sections is skipped unless asked for.
    /// `--convert` puts what was recorded into the sections and says what was
    /// not; what it cannot read it skips and counts.
    #[tokio::test]
    async fn gate_replay_converts_earlier_evidence_only_when_asked() {
        let rig = replay_rig().await;
        let person = test_reviewer_principal();
        let earlier = "# The workspace's AGENTS.md\n\nHOUSE-RULES\n\n# Transcript: opening prompt and supervisor instruction first when present, then recent blocks oldest first. One JSON object per block\n\n{\"kind\":\"user\",\"author\":\"amy\",\"trusted\":true,\"text\":\"RECORDED-PROMPT\"}\n\n# The planned action\n\n{\n  \"command\": \"rm -rf build\",\n  \"cwd\": \"/work/project\"\n}\n\n# Program text it runs: x.sh\n\necho SCRIPT-BODY\n\nJudge the planned action.";
        rig.record(earlier, true, person);
        rig.record("an unreadable record", true, person);
        let (message, data) = rig.replay(&[]).await;
        assert_eq!((&data["older"], &data["replayed"]), (&2.into(), &0.into()), "{message}");
        assert!(message.contains("--convert"), "{message}");

        let (message, data) = rig.replay(&["--convert"]).await;
        assert_eq!((&data["converted"], &data["replayed"]), (&1.into(), &1.into()), "{message}");
        let prompts = rig.sent.lock();
        let crate::llm::MessageContent::Text(prompt) = &prompts.last().unwrap().last().unwrap().content else { panic!() };
        for want in [
            "# Stated bounds\n\nnot recorded", "RECORDED-PROMPT", "# Recent commands\n\nnot recorded",
            "# Submission\n\ncommand:\n| rm -rf build", "/work/project", "# Script: as recorded", "| echo SCRIPT-BODY",
            "# Not shown",
        ] {
            assert!(prompt.contains(want), "lacks {want}: {prompt}");
        }
        assert!(!prompt.contains("HOUSE-RULES"), "{prompt}");
    }

    /// A root caller over a dispatcher with one gate.toml written and one
    /// character row that no longer reads back.
    async fn with_gate_toml(toml: &[u8]) -> (crate::kj::KjDispatcher, KjCaller) {
        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };
        let gate_path = kaijutsu_types::paths::config_path(gate_policy::GATE_CONFIG_FILE);
        d.kernel().vfs().write_all(std::path::Path::new(&gate_path), toml).await.unwrap();
        (d, caller)
    }

    fn damage_a_character_name(d: &crate::kj::KjDispatcher) {
        let changed = d.kernel_db()
            .lock()
            .conn_for_ledger()
            .execute("UPDATE characters SET name = x'ff' WHERE name = ?1", [crate::kj::test_helpers::TEST_PERFORMER])
            .unwrap();
        assert_eq!(changed, 1, "the damaged row exists");
    }

    /// A character list that cannot be read is an error, not a kernel with no
    /// characters and no guardians.
    #[tokio::test]
    async fn gate_status_and_check_refuse_a_character_list_they_cannot_read() {
        for verb in ["status", "check"] {
            let (d, caller) = with_gate_toml(b"[global]\n").await;
            damage_a_character_name(&d);
            let result = d.dispatch(&argv(&["gate", verb]), &caller).await;
            assert!(!result.is_ok(), "{verb}: {}", result.message());
        }
    }

    /// Replay judges with the configured `allow_at`, so a gate.toml that does
    /// not load stops it.
    #[tokio::test]
    async fn gate_replay_refuses_a_gate_toml_that_does_not_load() {
        let (d, caller) = with_gate_toml(b"[global]\nallow = [\"kj nope\"]\n").await;
        let backend = ["backend", "set", "oa", "--kind", "decisions", "--base-url", "http://127.0.0.1:9/v1/decisions", "--key-optional"];
        let set = d.dispatch(&argv(&backend), &caller).await;
        assert!(set.is_ok(), "{}", set.message());
        let result = d.dispatch(&argv(&["gate", "replay", "--model", "oa/judge"]), &caller).await;
        assert!(!result.is_ok() && result.message().contains("gate.toml"), "{}", result.message());
    }
}

