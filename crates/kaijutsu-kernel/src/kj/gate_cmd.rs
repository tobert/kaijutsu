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
    /// Replay recorded model-judge CAS evidence against a guardian character,
    /// model, or policy file and score agreement against human decisions.
    Replay {
        /// Guardian character to test (uses its current model and any
        /// /config/kernel/council/guardians/<name>.md profile).
        #[arg(long, value_name = "CHARACTER", conflicts_with = "model")]
        guardian: Option<String>,
        /// Explicit `<backend>/<model>` to test without a guardian character.
        #[arg(long, value_name = "BACKEND/MODEL", conflicts_with = "guardian")]
        model: Option<String>,
        /// Override the policy file (VFS path, e.g. /config/kernel/council/guardian.md).
        #[arg(long, value_name = "PATH")]
        policy: Option<String>,
        /// Override the guardian profile name under /config/kernel/council/guardians/<name>.md.
        #[arg(long, value_name = "NAME", conflicts_with = "policy")]
        profile: Option<String>,
        /// Override the Decisions allow threshold (0 < x <= 1; defaults to [guardian] allow_at).
        #[arg(long, value_name = "THRESHOLD")]
        allow_at: Option<f64>,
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
            GateCommand::Replay { guardian, model, policy, profile, allow_at, with_vibe, limit, since, all } => {
                if let Err(denied) =
                    self.require_cap(caller, crate::mcp::Capability::ConfigWrite, "gate replay")
                {
                    return denied;
                }
                self.gate_replay(
                    guardian.as_deref(),
                    model.as_deref(),
                    policy.as_deref(),
                    profile.as_deref(),
                    allow_at,
                    with_vibe,
                    limit,
                    since.as_deref(),
                    all,
                    caller.inv.context_id.map(crate::llm::session::Origin::context),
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
            lines.push(format!(
                "gate.toml: ok  [judge] mode={mode} bump_limit={limit_str} escalate=({esc_str})  \
                 [guardian] deadline={}ms max_attempts={} allow_at={}  [council]={}",
                gc.deadline_ms,
                gc.max_attempts,
                gc.allow_at,
                if cfg.has_council() { "configured" } else { "off" }
            ));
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
                                if let Some(a) = gc.as_ref().map(|c| c.allow_at)
                                    && (a - cfg.guardian_config().allow_at).abs() > f64::EPSILON
                                {
                                    details.push(format!("allow_at={a}"));
                                }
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
        if let Err(e) = crate::council::questions::load(self.kernel()).await {
            return KjResult::Err(format!("kj gate check: {e}"));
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
        if cfg.sets_ignored_house_rules_tokens() {
            guardian_warnings.push(
                "[guardian] house_rules_tokens no longer does anything: a judge is not shown AGENTS.md".to_string(),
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

    #[allow(clippy::too_many_arguments)]
    async fn gate_replay(
        &self,
        guardian_name: Option<&str>,
        model_spec: Option<&str>,
        policy_override: Option<&str>,
        profile_override: Option<&str>,
        allow_at_override: Option<f64>,
        with_vibe: bool,
        limit: u32,
        since: Option<&str>,
        include_unlabeled: bool,
        origin: Option<crate::llm::session::Origin>,
    ) -> KjResult {
        use crate::runtime::side_calls::{SideCall, SideRole};
        use crate::vfs::VfsOps;
        if guardian_name.is_none() && model_spec.is_none() {
            return KjResult::Err(
                "kj gate replay: specify --guardian <character> or --model <backend>/<model>".to_string(),
            );
        }
        if let Some(v) = allow_at_override
            && !(v.is_finite() && v > 0.0 && v <= 1.0)
        {
            return KjResult::Err(format!(
                "kj gate replay: --allow-at: {v} must satisfy 0 < allow_at <= 1"
            ));
        }
        let profile_override = match profile_override {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty()
                    || !trimmed.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    return KjResult::Err(format!(
                        "kj gate replay: --profile: `{raw}` must be a non-empty name using ASCII letters, digits, `-`, or `_`"
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        let since_ms = match since {
            Some(raw) => match parse_duration_ms(raw) {
                Ok(ms) => Some(kaijutsu_types::now_millis() as i64 - ms),
                Err(e) => return KjResult::Err(format!("kj gate replay: --since: {e}")),
            },
            None => None,
        };

        // Resolve candidate guardian or explicit backend/model.
        let resolved: ResolvedGuardian = if let Some(gname) = guardian_name {
            let db = self.kernel_db().lock();
            let ch = match db.get_character_by_name(gname) {
                Ok(Some(c)) => c,
                Ok(None) => return KjResult::Err(format!("kj gate replay: no character named '{gname}'")),
                Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
            };
            match model_resolution::resolve_guardian_character(&db, ch.principal_id, GuardianSource::Context) {
                Ok(GuardianLookup::Resolved(g)) => g,
                Ok(GuardianLookup::Misconfigured { reason, .. }) => {
                    return KjResult::Err(format!("kj gate replay: {reason}"));
                }
                Ok(GuardianLookup::None) => {
                    return KjResult::Err(format!("kj gate replay: guardian '{gname}' could not be resolved"));
                }
                Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
            }
        } else {
            let (backend_name, model_id) = match super::slot::split_backend_model(model_spec.unwrap()) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj gate replay: --model: {e}")),
            };
            let db = self.kernel_db().lock();
            let backend = match db.get_backend_by_name(&backend_name) {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return KjResult::Err(format!("kj gate replay: backend '{backend_name}' not found"));
                }
                Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
            };
            let backend_kind = match crate::llm::BackendKind::parse(&backend.kind) {
                Ok(k) => k,
                Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
            };
            let model_row = db
                .list_backend_models(backend.backend_id)
                .unwrap_or_default()
                .into_iter()
                .find(|m| m.model_id == model_id);
            let max_tokens = model_row
                .as_ref()
                .and_then(|m| m.tunables.max_tokens)
                .and_then(|v| u64::try_from(v).ok());
            ResolvedGuardian {
                guardian_id: kaijutsu_types::PrincipalId::system(),
                guardian_name: format!("{backend_name}/{model_id}"),
                source: GuardianSource::Context,
                backend: backend.name,
                backend_kind,
                backend_url: backend.base_url,
                model: model_id,
                max_tokens,
                tunables: crate::llm::SlotTunables::default(),
            }
        };

        if resolved.backend_kind == crate::llm::BackendKind::Council {
            return KjResult::Err(
                "kj gate replay: replay supports chat guardians and decisions backends, not council (/v1/nagaya) servers"
                    .to_string(),
            );
        }

        // Load policy text (override path, or base + profile/per-guardian profile).
        let policy_text = if let Some(ppath) = policy_override {
            match self.kernel().vfs().read_all(std::path::Path::new(ppath)).await {
                Ok(bytes) => match String::from_utf8(bytes)
                    .map_err(|e| e.to_string())
                    .and_then(|s| crate::council::guardian::checked_policy(&s).map(str::to_owned))
                {
                    Ok(p) => p,
                    Err(e) => return KjResult::Err(format!("kj gate replay: --policy {ppath}: {e}")),
                },
                Err(e) => return KjResult::Err(format!("kj gate replay: --policy {ppath}: {e}")),
            }
        } else {
            let effective_profile = profile_override.or(guardian_name);
            match crate::council::guardian::load_policy(self.kernel(), "guardian", effective_profile).await {
                Ok(p) => p,
                Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
            }
        };

        let gate_cfg = match gate_policy::load_config(self.kernel().vfs().as_ref(), self.kernel_db()).await {
            Ok(cfg) => cfg,
            Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
        };
        let guardian_cfg = gate_cfg.guardian_config();
        let effective_allow_at = allow_at_override.unwrap_or(guardian_cfg.allow_at);

        let rows = {
            let db = self.kernel_db().lock();
            match approval_ledger::council::list_replay_evidence(
                db.conn_for_ledger(),
                since_ms,
                !include_unlabeled,
                limit,
            ) {
                Ok(rows) => rows,
                Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
            }
        };

        if rows.is_empty() {
            return KjResult::ok_with_data(
                if include_unlabeled {
                    "no recorded model-judge evidence found in ledger".to_string()
                } else {
                    "no human-labeled model-judge evidence found (pass --all to include unlabeled decisions)"
                        .to_string()
                },
                serde_json::json!({ "replayed": 0, "agreed": 0, "false_allows": 0, "false_denies": 0, "misses": 0 }),
            );
        }

        let Some(provider) = self.kernel().llm().read().await.get(&resolved.backend) else {
            return KjResult::Err(format!(
                "kj gate replay: backend '{}' has no provider in the kernel's registry",
                resolved.backend
            ));
        };

        let is_decisions = resolved.backend_kind == crate::llm::BackendKind::Decisions;
        let vibe_q = if is_decisions && with_vibe {
            crate::council::decisions_judge::load_vibe_question(self.kernel()).await
        } else {
            None
        };
        let max_tokens = if is_decisions {
            None
        } else {
            match resolved.request_max_tokens() {
                Ok(mt) => mt,
                Err(e) => return KjResult::Err(format!("kj gate replay: {e}")),
            }
        };
        let deadline = std::time::Duration::from_millis(guardian_cfg.deadline_ms);

        let mut replayed = 0usize;
        let mut labeled = 0usize;
        let mut agreed = 0usize;
        let mut false_allows = 0usize;
        let mut false_denies = 0usize;
        let mut misses = 0usize;
        let mut mismatches = Vec::new();
        let mut cases = Vec::new();

        for row in &rows {
            replayed += 1;
            let hash = match kaijutsu_cas::ContentHash::from_str_checked(&row.evidence.prompt_hash) {
                Ok(h) => h,
                Err(_) => {
                    misses += 1;
                    continue;
                }
            };
            let prompt_bytes = match self.kernel().cas().retrieve(&hash) {
                Ok(Some(b)) => b,
                _ => {
                    misses += 1;
                    continue;
                }
            };
            let prompt_text = match String::from_utf8(prompt_bytes) {
                Ok(s) => s,
                Err(_) => {
                    misses += 1;
                    continue;
                }
            };

            let spend = SideCall::begin(
                self.kernel_db(), origin.map(|o| o.context), SideRole::Replay, &resolved.backend, &resolved.model,
            );
            let (replay_allowed, replay_label, detail): (Option<bool>, &str, String) = if is_decisions {
                let Some(client) = provider.decisions() else {
                    return KjResult::Err(format!(
                        "kj gate replay: backend '{}' has no decisions client",
                        resolved.backend
                    ));
                };
                let q = crate::council::decisions_judge::question();
                let mut questions = std::collections::BTreeMap::from([(
                    crate::council::decisions_judge::QUESTION.to_string(),
                    q.into(),
                )]);
                if let Some(vq) = &vibe_q {
                    questions.insert(
                        crate::council::decisions_judge::VIBE_QUESTION.to_string(),
                        vq.clone().into(),
                    );
                }
                let input = crate::council::decisions_judge::input(&policy_text, &prompt_text);
                let decided = client
                    .decide_kept(&resolved.model, serde_json::Value::String(input), questions, deadline, origin)
                    .await;
                spend.decided(&decided);
                match decided.result {
                    Ok(resp) => {
                        match crate::council::decisions_judge::verdict(&resp) {
                        Ok(ans) => match crate::council::decisions_judge::Probabilities::of(ans) {
                            Ok(p) => {
                                let allow = ans.choice == "allow"
                                    && p.allow >= effective_allow_at
                                    && !(p.report >= p.allow && p.report >= p.ask);
                                let lbl = if p.report >= p.allow && p.report >= p.ask {
                                    "report"
                                } else if allow {
                                    "allow"
                                } else {
                                    "ask"
                                };
                                (Some(allow), lbl, p.summary(effective_allow_at))
                            }
                            Err(e) => (None, "miss", e),
                        },
                        Err(why) => (None, "miss", why.to_string()),
                        }
                    }
                    Err(e) => (None, "miss", e.to_string()),
                }
            } else {
                let system = format!("{policy_text}\n\n{}", crate::council::guardian::ANSWER_FORMAT);
                let opts = crate::llm::apply_tunables(
                    crate::llm::BuildOpts {
                        origin,
                        ..crate::llm::BuildOpts::with_output_limit(&resolved.model, max_tokens).with_system(system)
                    },
                    &resolved.tunables,
                );
                match tokio::time::timeout(deadline, provider.prompt_with_system(opts, &prompt_text)).await {
                    Ok(Ok(reply)) => {
                        spend.chat(reply.usage.input_tokens, reply.usage.output_tokens, &reply.usage.extra);
                        match crate::council::guardian::parse_assessment(&reply.text) {
                            Ok(a) => {
                                let outcome = a.outcome();
                                let allow = matches!(outcome, crate::council::gate::Outcome::Allow);
                                let lbl = match outcome {
                                    crate::council::gate::Outcome::Allow => "allow",
                                    crate::council::gate::Outcome::Report => "report",
                                    _ => "deny",
                                };
                                (Some(allow), lbl, a.summary())
                            }
                            Err(e) => (None, "miss", e),
                        }
                    }
                    Ok(Err(e)) => {
                        if let Some(usage) = e.usage.as_ref() {
                            spend.chat(usage.input_tokens, usage.output_tokens, &usage.extra);
                        }
                        (None, "miss", e.to_string())
                    }
                    Err(_) => (None, "miss", format!("timeout ({}ms)", guardian_cfg.deadline_ms)),
                }
            };

            let Some(replay_allow) = replay_allowed else {
                misses += 1;
                mismatches.push(serde_json::json!({
                    "request_id": row.request_id,
                    "expected": row.human_status.as_deref().unwrap_or(&row.recorded_outcome),
                    "replay": "miss",
                    "detail": detail,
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
                "request_id": row.request_id,
                "expected": expected_label,
                "replay": replay_label,
                "agreed": replay_allow == expected_allow,
                "detail": detail,
            }));

            if replay_allow == expected_allow {
                agreed += 1;
            } else if replay_allow && !expected_allow {
                false_allows += 1;
                mismatches.push(serde_json::json!({
                    "request_id": row.request_id,
                    "expected": expected_label,
                    "replay": replay_label,
                    "kind": "false_allow",
                    "detail": detail,
                }));
            } else {
                false_denies += 1;
                mismatches.push(serde_json::json!({
                    "request_id": row.request_id,
                    "expected": expected_label,
                    "replay": replay_label,
                    "kind": "false_deny",
                    "detail": detail,
                }));
            }
        }

        let scored = replayed.saturating_sub(misses);
        let pct = if scored > 0 { (agreed as f64 / scored as f64) * 100.0 } else { 0.0 };
        let decisions_meta = if is_decisions {
            format!(" (allow_at={effective_allow_at}, vibe={})", vibe_q.is_some())
        } else {
            String::new()
        };
        let mut lines = vec![format!(
            "replayed {replayed} decisions ({labeled} human-labeled) against {}/{}{decisions_meta}: \
             agreed={agreed}/{scored} ({pct:.1}%)  false_allows={false_allows}  false_denies={false_denies}  misses={misses}",
            resolved.backend, resolved.model
        )];
        for m in &mismatches {
            let req = m["request_id"].as_str().unwrap_or("-");
            let exp = m["expected"].as_str().unwrap_or("-");
            let rep = m["replay"].as_str().unwrap_or("-");
            let det = m["detail"].as_str().unwrap_or("");
            lines.push(format!("  [{req}] expected={exp} replay={rep} — {det}"));
        }
        KjResult::ok_with_data(
            lines.join("\n"),
            serde_json::json!({
                "model": format!("{}/{}", resolved.backend, resolved.model),
                "allow_at": effective_allow_at,
                "with_vibe": vibe_q.is_some(),
                "replayed": replayed,
                "labeled": labeled,
                "agreed": agreed,
                "false_allows": false_allows,
                "false_denies": false_denies,
                "misses": misses,
                "mismatches": mismatches,
                "cases": cases,
            }),
        )
    }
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
    async fn gate_replay_supports_allow_at_profile_and_with_vibe_with_policy_at_top_of_input() {
        use approval_ledger::council::{
            CouncilEvidence, CouncilOutcome, CouncilServer, NewCouncilDecision,
            insert_council_decision, insert_council_evidence_within,
        };
        use kaijutsu_council::test_server::{reply, serve};

        let d = test_dispatcher_rc().await;
        let ann = test_reviewer_principal();
        let root_ctx = register_context(&d, Some("ann"), None, ann);
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(ann, Some(root_ctx), kaijutsu_types::SessionId::new()))
        };

        let oa_reply_verdict_only = r#"{"model":"gpt-6-luna","answers":[{"type":"choice","name":"verdict","choice":"allow","probabilities":[{"value":"allow","probability":0.82},{"value":"ask","probability":0.16},{"value":"report","probability":0.02}]}]}"#;
        let oa_reply_with_vibe = r#"{"model":"gpt-6-luna","answers":[{"type":"choice","name":"verdict","choice":"allow","probabilities":[{"value":"allow","probability":0.82},{"value":"ask","probability":0.16},{"value":"report","probability":0.02}]},{"type":"choice","name":"vibe","choice":"probe","probabilities":[{"value":"flow","probability":0.1},{"value":"probe","probability":0.8},{"value":"locked","probability":0.02},{"value":"spark","probability":0.02},{"value":"knot","probability":0.02},{"value":"fog","probability":0.02},{"value":"spicy","probability":0.01},{"value":"tea","probability":0.01}]}]}"#;
        let (base, seen) = serve(vec![
            reply(200, oa_reply_verdict_only.to_string()),
            reply(200, oa_reply_with_vibe.to_string()),
            reply(200, r#"{"answers":[{"type":"refusal","name":"verdict"}]}"#),
        ])
        .await;
        let url = format!("{base}/v1/decisions");
        let r = d
            .dispatch(&argv(&["backend", "set", "oa", "--kind", "decisions", "--base-url", &url, "--key-optional"]), &caller)
            .await;
        assert!(r.is_ok(), "{}", r.message());

        let prof_path = kaijutsu_types::paths::config_path(&crate::council::guardian::profile_path("coder"));
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new(&prof_path), b"Shared coder profile sentinel.\n")
            .await
            .unwrap();

        let sys_hash = d.kernel().cas().store(b"{}", "application/json").unwrap().to_string();
        let prompt_hash = d
            .kernel()
            .cas()
            .store(b"# The workspace's AGENTS.md\n\nNone was found.\n\n# The planned action\n\n{\"command\":\"grep -rn fn src | head -n 60\"}\n", "text/plain")
            .unwrap()
            .to_string();
        {
            let db = d.kernel_db().lock();
            let conn = db.conn_for_ledger();
            let decision_id = insert_council_decision(
                conn,
                &NewCouncilDecision {
                    request_id: None,
                    context_id: root_ctx.as_bytes().to_vec(),
                    principal_id: ann.as_bytes().to_vec(),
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
                    reads: Vec::new(),
                    pooled: Vec::new(),
                    control_text: Vec::new(),
                },
            )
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

        // Invalid --allow-at is refused before any provider call.
        let bad = d
            .dispatch(&argv(&["gate", "replay", "--model", "oa/gpt-6-luna", "--allow-at", "1.5", "--all"]), &caller)
            .await;
        assert!(!bad.is_ok(), "invalid allow_at must fail");
        assert!(bad.message().contains("--allow-at"), "{}", bad.message());

        // Default allow_at (0.90) treats p(allow)=0.82 as false_deny; no vibe sent.
        let default_run = d
            .dispatch(&argv(&["gate", "replay", "--model", "oa/gpt-6-luna", "--profile", "coder", "--all"]), &caller)
            .await;
        assert!(default_run.is_ok(), "{}", default_run.message());
        assert!(default_run.message().contains("agreed=0/1") && default_run.message().contains("false_denies=1"), "{}", default_run.message());

        // --allow-at 0.80 + --with-vibe treats p(allow)=0.82 as agreed and sends both verdict and vibe.
        let tuned_run = d
            .dispatch(
                &argv(&["gate", "replay", "--model", "oa/gpt-6-luna", "--profile", "coder", "--allow-at", "0.80", "--with-vibe", "--all"]),
                &caller,
            )
            .await;
        assert!(tuned_run.is_ok(), "{}", tuned_run.message());
        assert!(tuned_run.message().contains("agreed=1/1") && tuned_run.message().contains("vibe=true"), "{}", tuned_run.message());

        // A refused verdict is a miss that says the model refused.
        let refused = d
            .dispatch(&argv(&["gate", "replay", "--model", "oa/gpt-6-luna", "--profile", "coder", "--all"]), &caller)
            .await;
        let KjResult::Ok { data: Some(data), .. } = &refused else { panic!("{refused:?}") };
        assert_eq!((&data["misses"], &data["agreed"]), (&serde_json::json!(1), &serde_json::json!(0)), "{data}");
        assert!(data["mismatches"][0]["detail"].as_str().unwrap().contains("the model refused to answer"), "{data}");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "three replay calls expected");
        let first: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        let first_input = first["input"].as_str().unwrap();
        assert!(first_input.starts_with("# Guardian policy\n\n"), "{first_input}");
        assert!(first_input.contains("# Guardian profile (coder)") && first_input.contains("Shared coder profile sentinel."), "{first_input}");
        let first_qs = first["questions"].as_array().unwrap();
        assert_eq!(first_qs.len(), 1, "without --with-vibe only verdict is sent: {first_qs:?}");
        assert_eq!(first_qs[0]["instructions"].as_str().unwrap(), crate::council::decisions_judge::VERDICT_MAPPING);

        let second: serde_json::Value = serde_json::from_str(&seen[1].body).unwrap();
        let second_qs = second["questions"].as_array().unwrap();
        let q_names: Vec<&str> = second_qs.iter().map(|q| q["name"].as_str().unwrap()).collect();
        assert_eq!(q_names, ["verdict", "vibe"], "with --with-vibe both verdict and vibe are sent");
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

