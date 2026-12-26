//! `kj character slot` and `kj character model` — the models a character
//! runs.
//!
//! `kj character model set|unset|show` holds the character's **one model**.
//! A context copies it under role `model`, which its turns run on, and under
//! `distill` when the character has no `distill` slot. A root character runs
//! no model.
//!
//! A character also holds **slots**: `distill`, a cheaper model
//! that summarizes for `kj fork --compact` and `kj drift pull|merge`,
//! `gate`, the model that judges the gate: a council server (a backend of kind
//! `council`, `docs/council.md`, "Configuration"), a decisions backend (kind
//! `decisions`), or a chat model, the guardian (`docs/approval-identity.md`,
//! "The guardian"), and `image`, `audio`, and `video`, the models that read
//! media for the character (`docs/contexts.md`). No other role exists: the
//! judge is a character of its own, whose model is its council server.
//!
//! A slot names a backend + model and may set any request parameter. A
//! parameter the slot leaves unset is read from the model's `backend_models`
//! row when a context's slots are written; after that nothing reads the
//! character's slots, so a change reaches a context when it is rotated.
//!
//! The kernel ships **no factory slots**: which model plays which seat is an
//! operator or agent decision, and shipping one would be the kernel guessing.
//! A turn reads its model from the context's own slots
//! (`model_resolution::context_model`), never from the character's.

use clap::Subcommand;

use crate::kernel_db::{CharacterModelRow, CharacterSlotRow};

use super::{KjDispatcher, KjResult};

#[derive(Subcommand, Debug)]
pub(super) enum CharacterSlotCommand {
    /// Create or replace one role's slot on a character.
    Set {
        /// The character's name
        character: String,
        /// Role: `distill` for the model that summarizes for `kj fork
        /// --compact` and `kj drift pull|merge`, or `image`, `audio`, or
        /// `video` for the models that read media for the character (`kj
        /// shadow describe` uses `image`). A character whose own
        /// model reads images or audio needs no slot for them, except images
        /// on a chat-completions backend. The character's chat model (or a
        /// guardian character's judging model) is `kj character model set`
        role: String,
        /// The model as `<backend>/<model>`, split at the first `/`, as `kj
        /// character show` prints it (for example `deepseek/deepseek-flash`).
        /// `kj backend list` names the backends and `kj models` the models
        #[arg(value_name = "BACKEND/MODEL")]
        model: String,
        /// Maximum response tokens. Omit to use the backend model's limit.
        /// ChatGPT ignores this setting. Council slots can omit the limit for
        /// gate decisions, but need it to generate text.
        #[arg(long = "max-tokens")]
        max_tokens: Option<u64>,
        /// Sampling temperature, 0.0..=2.0
        #[arg(long)]
        temperature: Option<f64>,
        /// Nucleus sampling, (0.0, 1.0]
        #[arg(long = "top-p")]
        top_p: Option<f64>,
        /// Provider effort ladder token (e.g. low, high, max). `persistent`
        /// lets gpt-6.3-astra on the Responses API pace itself
        #[arg(long)]
        effort: Option<String>,
        /// Extended-thinking token budget
        #[arg(long = "thinking-budget")]
        thinking_budget: Option<u64>,
        /// Extended-thinking style: budget needs --thinking-budget below max tokens
        #[arg(long = "thinking-style", value_parser = ["off", "auto", "adaptive", "budget"])]
        thinking_style: Option<String>,
    },
    /// Remove one role's slot from a character.
    #[command(alias = "rm")]
    Unset {
        /// The character's name
        character: String,
        /// Role: `distill`, `image`, `audio`, or `video`
        role: String,
    },
    /// List a character's slots.
    #[command(alias = "ls")]
    List {
        /// The character's name
        character: String,
    },
}

/// The values `--preview-kib` takes (`PreviewLimit::MIN_KIB..=MAX_KIB`).
const PREVIEW_KIB_RANGE: std::ops::RangeInclusive<i64> = {
    use crate::runtime::embedded_kaish::PreviewLimit;
    PreviewLimit::MIN_KIB as i64..=PreviewLimit::MAX_KIB as i64
};

#[derive(Subcommand, Debug)]
pub(super) enum CharacterModelCommand {
    /// Set the character's model, replacing the one it has. A context copies
    /// it under role `model`, which its turns run on, and under `distill`
    /// when the character has no `distill` slot. The copy is made when the
    /// context is, so a change reaches a running context at `kj context
    /// rotate`. A root character refuses it.
    Set {
        /// The character's name
        character: String,
        /// The model as `<backend>/<model>`, split at the first `/`, as `kj
        /// character show` prints it (for example `deepseek/deepseek-flash`).
        /// `kj backend list` names the backends and `kj models` the models
        #[arg(value_name = "BACKEND/MODEL")]
        model: String,
        /// Maximum response tokens. Omit to use the backend model's limit.
        /// ChatGPT ignores this setting. A council model without a limit can
        /// judge gate decisions or run `--decide` turns, but cannot generate
        /// text.
        #[arg(long = "max-tokens")]
        max_tokens: Option<u64>,
        /// Sampling temperature, 0.0..=2.0
        #[arg(long)]
        temperature: Option<f64>,
        /// Nucleus sampling, (0.0, 1.0]
        #[arg(long = "top-p")]
        top_p: Option<f64>,
        /// Provider effort ladder token (e.g. low, high, max). `persistent`
        /// lets gpt-6.3-astra on the Responses API pace itself
        #[arg(long)]
        effort: Option<String>,
        /// Extended-thinking token budget
        #[arg(long = "thinking-budget")]
        thinking_budget: Option<u64>,
        /// Extended-thinking style: budget needs --thinking-budget below max tokens
        #[arg(long = "thinking-style", value_parser = ["off", "auto", "adaptive", "budget"])]
        thinking_style: Option<String>,
        /// Decision program: the VFS path of a JSON file, such as
        /// `/config/rc/musician/programs/bass-bars.json`. A turn then builds
        /// its reply from council decisions, and the server samples no
        /// tokens. Needs a council backend. Setting the model without
        /// `--decide` clears the program
        #[arg(long)]
        decide: Option<String>,
        /// Shell output, in KiB from 4 to 48, that the model reads whole.
        /// Longer output reaches it as its first 30% and last 60% with the gap
        /// marked, and the full output stays readable in `/v/cas`. Setting
        /// the model without `--preview-kib` restores 40 KiB. A context
        /// copies this when it is made or rotated
        #[arg(long = "preview-kib", value_parser = clap::value_parser!(u32).range(PREVIEW_KIB_RANGE))]
        preview_kib: Option<u32>,
        /// The most tokens this character's contexts should hold, when that is
        /// less than the model's window. Fill percentages and the warning at
        /// 90% count against it; nothing is cut or refused. Setting the model
        /// without `--context-cap` clears it. A context copies this when it is
        /// made or rotated
        #[arg(long = "context-cap", value_parser = clap::value_parser!(u32).range(1..))]
        context_cap: Option<u32>,
        /// Answer length the Responses API asks for (`text.verbosity`).
        /// Without it the request carries no length setting. Other backends
        /// ignore it. Setting the model without `--verbosity` clears it. A
        /// context copies this when it is made or rotated
        #[arg(long, value_parser = crate::kernel_db::VERBOSITIES)]
        verbosity: Option<String>,
        /// Reasoning summary the Responses API asks for. Without it the
        /// route asks for `auto`; `none` asks for no summary. Other backends
        /// ignore it. Setting the model without `--reasoning-summary` clears
        /// it. A context copies this when it is made or rotated
        #[arg(long = "reasoning-summary", value_parser = crate::kernel_db::REASONING_SUMMARIES)]
        reasoning_summary: Option<String>,
        /// How the Responses API replays the `phase` on assistant messages.
        /// Without it, each message carries the phase the server gave it.
        /// `on` also marks a message the server left bare: `commentary`
        /// before a tool call, `final_answer` on a finished turn's last
        /// message. `off` sends none. Other backends ignore it. Setting the model without
        /// `--replay-phase` clears it. A context copies this when it is made
        /// or rotated
        #[arg(long = "replay-phase", value_parser = crate::kernel_db::REPLAY_PHASES)]
        replay_phase: Option<String>,
    },
    /// Remove the character's model. Role slots stay. Contexts keep the
    /// slots they copied until they are rotated.
    #[command(alias = "rm")]
    Unset {
        /// The character's name
        character: String,
    },
    /// Show the character's model.
    Show {
        /// The character's name
        character: String,
    },
    /// Hosted tools the character's model offers: tools the model provider
    /// runs inside its own reply, such as web search, which the kernel
    /// records and never runs. A context copies them into its `model` slot
    /// when it is made, so a change reaches a running context at `kj
    /// context rotate`
    #[command(subcommand)]
    Hosted(HostedToolCommand),
}

/// `kj character model hosted`: hosted tools on a character's model.
#[derive(Subcommand, Debug)]
pub(super) enum HostedToolCommand {
    /// Offer a hosted tool on the character's model, replacing one of the
    /// same name.
    ///
    /// `kj character model hosted set 'coder' 'web_search' --type 'web_search_20250305' --max-uses 3`
    ///
    /// The model's backend must run it, with the options its provider
    /// takes: `anthropic` runs `web_search` as `web_search_20250305` and
    /// `web_fetch` as `web_fetch_20250910` (every option); `chatgpt` runs
    /// `web_search` as `web_search` (allowed domains only); `gemini` runs
    /// `web_search` as `google_search` (no options). Each call is
    /// billed by the provider; `kj price set-tool` prices it for `kj context
    /// info`
    Set {
        /// The character's name
        character: String,
        /// The tool's name, which its calls carry, such as `web_search`
        tool: String,
        /// The provider's versioned tool type, such as `web_search_20250305`
        #[arg(long = "type", value_name = "WIRE_TYPE")]
        wire_type: String,
        /// The most calls the provider may make for one request, 1 or more.
        /// Omit to leave it to the provider
        #[arg(long = "max-uses", value_parser = clap::value_parser!(u32).range(1..))]
        max_uses: Option<u32>,
        /// A host the tool may reach (repeat for more). With any, it reaches
        /// only these. Conflicts with --block-domain
        #[arg(long = "allow-domain", value_name = "HOST", conflicts_with = "block")]
        allow: Vec<String>,
        /// A host the tool may not reach (repeat for more)
        #[arg(long = "block-domain", value_name = "HOST")]
        block: Vec<String>,
    },
    /// Take a hosted tool off the character's model. Contexts keep the copy
    /// they made until they are rotated
    #[command(alias = "rm")]
    Remove {
        /// The character's name
        character: String,
        /// The tool's name, such as `web_search`
        tool: String,
    },
}

/// Split a `<backend>/<model>` value at the first `/`. Backend names hold no
/// `/` (`kj backend set` refuses one), while model ids may (`zai-org/GLM-5.3`).
/// A value with no `/`, or an empty half, refuses with the form.
pub(super) fn split_backend_model(value: &str) -> Result<(String, String), String> {
    match value.trim().split_once('/') {
        Some((backend, model)) if !backend.trim().is_empty() && !model.trim().is_empty() => {
            Ok((backend.trim().to_string(), model.trim().to_string()))
        }
        _ => Err(format!(
            "model '{value}' must be <backend>/<model>, such as deepseek/deepseek-flash; \
             `kj backend list` names the backends and `kj models` lists their models"
        )),
    }
}

/// The structured form of a character's model, or null.
pub(super) fn model_data(
    model: Option<&CharacterModelRow>,
    backends: &std::collections::HashMap<kaijutsu_types::BackendId, String>,
) -> serde_json::Value {
    let Some(m) = model else { return serde_json::Value::Null };
    serde_json::json!({
        "backend": backends.get(&m.backend_id).cloned().unwrap_or_else(|| "(missing backend)".to_string()),
        "model": m.model,
        "max_tokens": m.max_tokens,
        "temperature": m.temperature,
        "top_p": m.top_p,
        "effort": m.effort,
        "thinking_budget": m.thinking_budget,
        "thinking_style": m.thinking_style,
        "decide": m.decide,
        "preview_kib": m.preview_kib,
        "context_cap": m.context_cap,
        "verbosity": m.verbosity,
        "reasoning_summary": m.reasoning_summary,
        "replay_phase": m.replay_phase,
    })
}

/// `backend/model [knobs]` for a character's model.
pub(super) fn model_summary(
    m: &CharacterModelRow,
    backends: &std::collections::HashMap<kaijutsu_types::BackendId, String>,
) -> String {
    let backend = backends.get(&m.backend_id).cloned().unwrap_or_else(|| "(missing backend)".to_string());
    let mut knobs = knob_list(m.max_tokens, m.temperature, m.top_p, m.effort.as_deref(), m.thinking_budget, m.thinking_style.as_deref());
    if let Some(path) = &m.decide {
        knobs.push(format!("decide={path}"));
    }
    if let Some(kib) = m.preview_kib {
        knobs.push(format!("preview_kib={kib}"));
    }
    if let Some(cap) = m.context_cap {
        knobs.push(format!("context_cap={cap}"));
    }
    if let Some(v) = &m.verbosity {
        knobs.push(format!("verbosity={v}"));
    }
    if let Some(v) = &m.reasoning_summary {
        knobs.push(format!("reasoning_summary={v}"));
    }
    if let Some(v) = &m.replay_phase {
        knobs.push(format!("replay_phase={v}"));
    }
    if knobs.is_empty() {
        format!("{backend}/{} (no parameters set)", m.model)
    } else {
        format!("{backend}/{} [{}]", m.model, knobs.join(", "))
    }
}

fn knob_list(
    max_tokens: Option<i64>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    effort: Option<&str>,
    thinking_budget: Option<i64>,
    thinking_style: Option<&str>,
) -> Vec<String> {
    let mut knobs = Vec::new();
    if let Some(v) = max_tokens {
        knobs.push(format!("max_tokens={v}"));
    }
    if let Some(v) = temperature {
        knobs.push(format!("temperature={v}"));
    }
    if let Some(v) = top_p {
        knobs.push(format!("top_p={v}"));
    }
    if let Some(v) = effort {
        knobs.push(format!("effort={v}"));
    }
    if let Some(v) = thinking_budget {
        knobs.push(format!("thinking_budget={v}"));
    }
    if let Some(v) = thinking_style {
        knobs.push(format!("thinking_style={v}"));
    }
    knobs
}

impl KjDispatcher {
    pub(super) fn character_model(&self, cmd: CharacterModelCommand) -> KjResult {
        let db = self.kernel_db().lock();
        match cmd {
            CharacterModelCommand::Set {
                character,
                model,
                max_tokens,
                temperature,
                top_p,
                effort,
                thinking_budget,
                thinking_style,
                decide,
                preview_kib,
                context_cap,
                verbosity,
                reasoning_summary,
                replay_phase,
            } => {
                let (backend, model) = match split_backend_model(&model) {
                    Ok(pair) => pair,
                    Err(e) => return KjResult::Err(format!("kj character model set: {e}")),
                };
                let sheet = match db.get_character_by_name(&character) {
                    Ok(Some(sheet)) if sheet.retired_at.is_none() => sheet,
                    Ok(Some(_)) => {
                        return KjResult::Err(format!("kj character model set: '{character}' is retired"));
                    }
                    Ok(None) => {
                        return KjResult::Err(format!(
                            "kj character model set: character '{character}' not found (`kj character create '{character}'` first)"
                        ));
                    }
                    Err(e) => return KjResult::Err(format!("kj character model set: {e}")),
                };
                let b = match db.get_backend_by_name(&backend) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        return KjResult::Err(format!("kj character model set: backend '{backend}' not found"));
                    }
                    Err(e) => return KjResult::Err(format!("kj character model set: {e}")),
                };
                if decide.is_some() && !crate::model_resolution::is_council_kind(&b.kind) {
                    return KjResult::Err(format!(
                        "kj character model set: --decide needs a council backend, and backend '{backend}' is kind {}; \
                         `kj backend list` names the council backends",
                        b.kind
                    ));
                }
                if let Err(e) = db.set_character_model(&CharacterModelRow {
                    principal_id: sheet.principal_id,
                    backend_id: b.backend_id,
                    model: model.clone(),
                    max_tokens: max_tokens.map(|v| v as i64),
                    temperature,
                    top_p,
                    effort,
                    thinking_budget: thinking_budget.map(|v| v as i64),
                    thinking_style,
                    decide,
                    preview_kib: preview_kib.map(i64::from),
                    context_cap: context_cap.map(i64::from),
                    verbosity,
                    reasoning_summary,
                    replay_phase,
                }) {
                    return KjResult::Err(format!("kj character model set: {e}"));
                }
                let mut msg = format!("set the model of {character} → {backend}/{model}");
                msg.push_str(&context_cap_warning(&db, &b, &model, context_cap));
                msg.push_str(&max_tokens_warnings(&db, &character, &b, &model, max_tokens, thinking_budget));
                KjResult::ok(msg)
            }
            CharacterModelCommand::Unset { character } => {
                let sheet = match db.get_character_by_name(&character) {
                    Ok(Some(sheet)) => sheet,
                    Ok(None) => {
                        return KjResult::Err(format!("kj character model unset: character '{character}' not found"));
                    }
                    Err(e) => return KjResult::Err(format!("kj character model unset: {e}")),
                };
                match db.delete_character_model(sheet.principal_id) {
                    Ok(true) => KjResult::ok(format!("removed the model of {character}")),
                    Ok(false) => KjResult::Err(format!("kj character model unset: {character} has no model")),
                    Err(e) => KjResult::Err(format!("kj character model unset: {e}")),
                }
            }
            CharacterModelCommand::Show { character } => {
                let sheet = match db.get_character_by_name(&character) {
                    Ok(Some(sheet)) => sheet,
                    Ok(None) => {
                        return KjResult::Err(format!("kj character model show: character '{character}' not found"));
                    }
                    Err(e) => return KjResult::Err(format!("kj character model show: {e}")),
                };
                let model = match db.get_character_model(sheet.principal_id) {
                    Ok(m) => m,
                    Err(e) => return KjResult::Err(format!("kj character model show: {e}")),
                };
                let backends: std::collections::HashMap<_, _> = match db.list_backends() {
                    Ok(b) => b.into_iter().map(|b| (b.backend_id, b.name)).collect(),
                    Err(e) => return KjResult::Err(format!("kj character model show: {e}")),
                };
                let hosted = match db.character_hosted_tools(sheet.principal_id) {
                    Ok(h) => h,
                    Err(e) => return KjResult::Err(format!("kj character model show: {e}")),
                };
                let mut text = match &model {
                    Some(m) => format!("{character}: {}", model_summary(m, &backends)),
                    None => format!(
                        "{character} has no model (`kj character model set '{character}' BACKEND/MODEL`)"
                    ),
                };
                for tool in &hosted {
                    text.push_str(&format!("\n  hosted {}", hosted_summary(tool)));
                }
                let mut data = model_data(model.as_ref(), &backends);
                if let Some(object) = data.as_object_mut() {
                    object.insert("hosted".into(), serde_json::to_value(&hosted).expect("hosted tools serialize"));
                }
                KjResult::ok_with_data(text, data)
            }
            CharacterModelCommand::Hosted(cmd) => hosted_tool(&db, cmd),
        }
    }
}

/// `kj character model hosted set|remove`.
fn hosted_tool(db: &crate::kernel_db::KernelDb, cmd: HostedToolCommand) -> KjResult {
    let (verb, character) = match &cmd {
        HostedToolCommand::Set { character, .. } => ("set", character.clone()),
        HostedToolCommand::Remove { character, .. } => ("remove", character.clone()),
    };
    let sheet = match db.get_character_by_name(&character) {
        Ok(Some(sheet)) if sheet.retired_at.is_none() => sheet,
        Ok(Some(_)) => return KjResult::Err(format!("kj character model hosted {verb}: '{character}' is retired")),
        Ok(None) => return KjResult::Err(format!("kj character model hosted {verb}: character '{character}' not found")),
        Err(e) => return KjResult::Err(format!("kj character model hosted {verb}: {e}")),
    };
    match cmd {
        HostedToolCommand::Set { tool, wire_type, max_uses, allow, block, .. } => {
            let spec = crate::llm::stream::HostedToolSpec {
                name: tool,
                wire_type,
                max_uses,
                allowed_domains: allow,
                blocked_domains: block,
            };
            match db.set_character_hosted_tool(sheet.principal_id, &spec) {
                Ok(()) => KjResult::ok(format!(
                    "{character}'s model offers hosted {}; contexts made from now on copy it",
                    hosted_summary(&spec)
                )),
                Err(e) => KjResult::Err(format!("kj character model hosted set: {e}")),
            }
        }
        HostedToolCommand::Remove { tool, .. } => match db.remove_character_hosted_tool(sheet.principal_id, &tool) {
            Ok(true) => KjResult::ok(format!("{character}'s model no longer offers hosted {tool}; contexts keep their copy")),
            Ok(false) => KjResult::Err(format!("kj character model hosted remove: {character} has no hosted tool {tool}")),
            Err(e) => KjResult::Err(format!("kj character model hosted remove: {e}")),
        },
    }
}

/// `name (wire_type) [options]` for a hosted tool.
pub(super) fn hosted_summary(tool: &crate::llm::stream::HostedToolSpec) -> String {
    let mut out = format!("{} ({})", tool.name, tool.wire_type);
    if let Some(max) = tool.max_uses {
        out.push_str(&format!(" max_uses={max}"));
    }
    if !tool.allowed_domains.is_empty() {
        out.push_str(&format!(" allow={}", tool.allowed_domains.join(",")));
    }
    if !tool.blocked_domains.is_empty() {
        out.push_str(&format!(" block={}", tool.blocked_domains.join(",")));
    }
    out
}

/// A note when the model's window is already below `cap`.
fn context_cap_warning(
    db: &crate::kernel_db::KernelDb, backend: &crate::kernel_db::BackendRow, model: &str, cap: Option<u32>,
) -> String {
    let window = db
        .list_backend_models(backend.backend_id)
        .ok()
        .and_then(|rows| rows.into_iter().find(|r| r.model_id == model))
        .and_then(|r| r.context_window);
    match (cap, window) {
        (Some(cap), Some(window)) if i64::from(cap) > window => format!(
            " — WARN: the model's window here is {window}, below the {cap} cap, so contexts take {window}. \
             `kj backend model set '{}' '{model}' --context-window N` raises it",
            backend.name
        ),
        _ => String::new(),
    }
}

/// Write-time warnings against the values a context would copy: the
/// source's own, else the model's row. Warn, not error: the write lands
/// either way, since pinning `max_tokens` on the model row right after can
/// make it valid.
fn max_tokens_warnings(
    db: &crate::kernel_db::KernelDb,
    character: &str,
    backend: &crate::kernel_db::BackendRow,
    model: &str,
    max_tokens: Option<u64>,
    thinking_budget: Option<u64>,
) -> String {
    let kind = crate::llm::BackendKind::parse(&backend.kind);
    if kind.as_ref().is_ok_and(|kind| !kind.sends_output_limit()) {
        return String::new();
    }
    let needs_max_tokens = kind.map_or(true, crate::llm::BackendKind::requires_slot_output_limit);
    let row_max_tokens = db
        .list_backend_models(backend.backend_id)
        .ok()
        .and_then(|rows| rows.into_iter().find(|r| r.model_id == model))
        .and_then(|r| r.tunables.max_tokens)
        .and_then(|v| u64::try_from(v).ok());
    match max_tokens.or(row_max_tokens) {
        None if needs_max_tokens => format!(
            " — WARN: no max_tokens in the settings or in the model's row. This backend \
             requires it to create a context for {character}. Set `--max-tokens` here or run \
             `kj backend model set '{}' '{model}' --max-tokens N`", backend.name
        ),
        Some(effective) => match thinking_budget {
            Some(tb) if tb >= effective => format!(
                " — WARN: thinking_budget ({tb}) >= effective max_tokens \
                 ({effective}) after the settings and model cascade; requests \
                 will fail at build time until one is raised or the other lowered"
            ),
            _ => String::new(),
        },
        None => String::new(),
    }
}

impl KjDispatcher {
    pub(super) fn character_slot(&self, cmd: CharacterSlotCommand) -> KjResult {
        let db = self.kernel_db().lock();
        match cmd {
            CharacterSlotCommand::Set {
                character,
                role,
                model,
                max_tokens,
                temperature,
                top_p,
                effort,
                thinking_budget,
                thinking_style,
            } => {
                if let Err(e) = crate::model_resolution::refuse_character_slot_role(&role, &character) {
                    return KjResult::Err(format!("kj character slot set: {e}"));
                }
                let (backend, model) = match split_backend_model(&model) {
                    Ok(pair) => pair,
                    Err(e) => return KjResult::Err(format!("kj character slot set: {e}")),
                };
                let sheet = match db.get_character_by_name(&character) {
                    Ok(Some(sheet)) if sheet.retired_at.is_none() => sheet,
                    Ok(Some(_)) => {
                        return KjResult::Err(format!("kj character slot set: '{character}' is retired"));
                    }
                    Ok(None) => {
                        return KjResult::Err(format!(
                            "kj character slot set: character '{character}' not found (`kj character create '{character}'` first)"
                        ));
                    }
                    Err(e) => return KjResult::Err(format!("kj character slot set: {e}")),
                };
                let b = match db.get_backend_by_name(&backend) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        return KjResult::Err(format!("kj character slot set: backend '{backend}' not found"));
                    }
                    Err(e) => return KjResult::Err(format!("kj character slot set: {e}")),
                };
                match db.set_character_slot(&CharacterSlotRow {
                    principal_id: sheet.principal_id,
                    role: role.clone(),
                    backend_id: b.backend_id,
                    model: model.clone(),
                    max_tokens: max_tokens.map(|v| v as i64),
                    temperature,
                    top_p,
                    effort,
                    thinking_budget: thinking_budget.map(|v| v as i64),
                    thinking_style,
                }) {
                    Ok(()) => {
                        let mut msg = format!("set {character}/{role} → {backend}/{model}");
                        msg.push_str(&max_tokens_warnings(&db, &character, &b, &model, max_tokens, thinking_budget));
                        KjResult::ok(msg)
                    }
                    Err(e) => KjResult::Err(format!("kj character slot set: {e}")),
                }
            }
            CharacterSlotCommand::Unset { character, role } => {
                if let Err(e) = crate::model_resolution::refuse_character_slot_role(&role, &character) {
                    return KjResult::Err(format!("kj character slot unset: {e}"));
                }
                let sheet = match db.get_character_by_name(&character) {
                    Ok(Some(sheet)) => sheet,
                    Ok(None) => {
                        return KjResult::Err(format!("kj character slot unset: character '{character}' not found"));
                    }
                    Err(e) => return KjResult::Err(format!("kj character slot unset: {e}")),
                };
                match db.delete_character_slot(sheet.principal_id, &role) {
                    Ok(true) => KjResult::ok(format!("removed {character}/{role}")),
                    Ok(false) => {
                        KjResult::Err(format!("kj character slot unset: {character} has no slot for '{role}'"))
                    }
                    Err(e) => KjResult::Err(format!("kj character slot unset: {e}")),
                }
            }
            CharacterSlotCommand::List { character } => {
                let sheet = match db.get_character_by_name(&character) {
                    Ok(Some(sheet)) => sheet,
                    Ok(None) => {
                        return KjResult::Err(format!("kj character slot list: character '{character}' not found"));
                    }
                    Err(e) => return KjResult::Err(format!("kj character slot list: {e}")),
                };
                let slots = match db.list_character_slots(sheet.principal_id) {
                    Ok(s) => s,
                    Err(e) => return KjResult::Err(format!("kj character slot list: {e}")),
                };
                let backends: std::collections::HashMap<_, _> = match db.list_backends() {
                    Ok(b) => b.into_iter().map(|b| (b.backend_id, b.name)).collect(),
                    Err(e) => return KjResult::Err(format!("kj character slot list: {e}")),
                };
                slot_listing(&character, &slots, &backends)
            }
        }
    }
}

/// The structured form of a character's slots: one object per role.
pub(super) fn slot_data(
    slots: &[CharacterSlotRow],
    backends: &std::collections::HashMap<kaijutsu_types::BackendId, String>,
) -> serde_json::Value {
    serde_json::Value::Array(
        slots
            .iter()
            .map(|s| {
                serde_json::json!({
                    "role": s.role,
                    "backend": backends.get(&s.backend_id).cloned().unwrap_or_else(|| "(missing backend)".to_string()),
                    "model": s.model,
                    "max_tokens": s.max_tokens,
                    "temperature": s.temperature,
                    "top_p": s.top_p,
                    "effort": s.effort,
                    "thinking_budget": s.thinking_budget,
                    "thinking_style": s.thinking_style,
                })
            })
            .collect(),
    )
}

/// The text and the structured form of a character's slots.
fn slot_listing(
    character: &str,
    slots: &[CharacterSlotRow],
    backends: &std::collections::HashMap<kaijutsu_types::BackendId, String>,
) -> KjResult {
    let mut lines = Vec::new();
    if slots.is_empty() {
        let roles = crate::model_resolution::CHARACTER_SLOT_ROLES.join("|");
        lines.push(format!("{character} has no slots (`kj character slot set '{character}' '{roles}' BACKEND/MODEL`)"));
    }
    for s in slots {
        let backend = backends.get(&s.backend_id).cloned().unwrap_or_else(|| "(missing backend)".to_string());
        let knobs = knob_list(s.max_tokens, s.temperature, s.top_p, s.effort.as_deref(), s.thinking_budget, s.thinking_style.as_deref());
        // Only the slot's own values are shown; the rest are read from the
        // model's row when a context's slots are copied, and printing them
        // here would read as a per-slot decision nobody made.
        let knob_str = if knobs.is_empty() {
            " (no parameters set)".to_string()
        } else {
            format!(" [{}]", knobs.join(", "))
        };
        lines.push(format!("  {:<12} {backend}/{}{knob_str}", s.role, s.model));
    }
    KjResult::ok_with_data(lines.join("\n"), slot_data(slots, backends))
}

// Verb class: kj/effect.rs
use super::effect::{Classify, Effect};

impl Classify for CharacterSlotCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::Set { .. } | Self::Unset { .. } => Effect::Write,
            Self::List { .. } => Effect::Read,
        }
    }
}

impl Classify for CharacterModelCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::Set { .. } | Self::Unset { .. } | Self::Hosted(_) => Effect::Write,
            Self::Show { .. } => Effect::Read,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn split_backend_model_trims_both_halves() {
        assert_eq!(super::split_backend_model(" deepseek/x ").unwrap(), ("deepseek".to_string(), "x".to_string()));
        assert_eq!(super::split_backend_model(" deepseek / x ").unwrap(), ("deepseek".to_string(), "x".to_string()));
        assert!(super::split_backend_model("deepseek/ ").is_err());
        assert!(super::split_backend_model(" /x").is_err());
    }

    use super::super::test_helpers::{test_caller, test_dispatcher};
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    async fn seeded() -> KjDispatcher {
        let d = test_dispatcher().await;
        {
            let db = d.kernel_db().lock();
            crate::test_backends::example_backends(&db);
        }
        d.reload_llm_registry().await.unwrap();
        let r = d.dispatch(&argv(&["character", "create", "house", "--rc", "actor"]), &test_caller()).await;
        assert!(r.is_ok(), "{}", r.message());
        let r = d.dispatch(&argv(&["backend", "set", "nagaya", "--kind", "council", "--base-url", "http://nagaya:8091", "--key-optional"]), &test_caller()).await;
        assert!(r.is_ok(), "{}", r.message());
        d
    }

    /// `--verbosity` and `--reasoning-summary` round-trip through `kj
    /// character model set`, `kj character model show` and `kj character
    /// show`, reach the model slot a context copies, and reach the request
    /// options of that context's turns. Setting the model again without
    /// them clears them.
    ///
    /// Falsified by a value lost at the row, the show output, the context
    /// copy, or the request options.
    #[tokio::test]
    async fn response_shape_settings_round_trip() {
        let d = seeded().await;
        let set = argv(&["character", "model", "set", "house", "deepseek/deepseek-flash", "--verbosity", "medium", "--reasoning-summary", "concise", "--replay-phase", "on"]);
        let r = d.dispatch(&set, &test_caller()).await;
        assert!(r.is_ok(), "{}", r.message());

        match d.dispatch(&argv(&["character", "model", "show", "house"]), &test_caller()).await {
            KjResult::Ok { message, data: Some(v), .. } => {
                assert!(message.contains("verbosity=medium") && message.contains("reasoning_summary=concise"), "{message}");
                assert!(message.contains("replay_phase=on"), "{message}");
                assert_eq!(v["replay_phase"], "on");
                assert_eq!((v["verbosity"].as_str(), v["reasoning_summary"].as_str()), (Some("medium"), Some("concise")));
            }
            other => panic!("{other:?}"),
        }
        match d.dispatch(&argv(&["character", "show", "house"]), &test_caller()).await {
            KjResult::Ok { message, data: Some(v), .. } => {
                assert!(message.contains("verbosity=medium"), "{message}");
                assert_eq!(v["model"]["verbosity"], "medium");
                assert_eq!(v["model"]["reasoning_summary"], "concise");
                assert_eq!(v["model"]["replay_phase"], "on");
            }
            other => panic!("{other:?}"),
        }

        let context = super::super::test_helpers::register_context(&d, Some("shaped"), None, kaijutsu_types::PrincipalId::new());
        let opts = {
            let db = d.kernel_db().lock();
            let performer = db.get_character_by_name("house").unwrap().unwrap().principal_id;
            db.write_context_character(context, performer, None, None).unwrap();
            let slot = db.context_slot(context, crate::model_resolution::MODEL).unwrap().expect("a model slot");
            assert_eq!((slot.verbosity.as_deref(), slot.reasoning_summary.as_deref()), (Some("medium"), Some("concise")));
            assert_eq!(slot.replay_phase.as_deref(), Some("on"));
            let distill = db.context_slot(context, crate::model_resolution::DISTILL).unwrap().expect("a distill slot");
            assert_eq!((distill.verbosity, distill.reasoning_summary, distill.replay_phase), (None, None, None), "a one-shot copy carries none");
            let model = crate::model_resolution::context_model(&db, context).unwrap().into_model().unwrap();
            crate::llm::apply_tunables(crate::llm::BuildOpts::new("m", 1), &model.tunables)
        };
        assert_eq!((opts.verbosity.as_deref(), opts.reasoning_summary.as_deref()), (Some("medium"), Some("concise")));
        assert_eq!(opts.replay_phase.as_deref(), Some("on"));

        let again = argv(&["character", "model", "set", "house", "deepseek/deepseek-flash"]);
        assert!(d.dispatch(&again, &test_caller()).await.is_ok());
        match d.dispatch(&argv(&["character", "model", "show", "house"]), &test_caller()).await {
            KjResult::Ok { data: Some(v), .. } => assert!(v["verbosity"].is_null() && v["reasoning_summary"].is_null() && v["replay_phase"].is_null(), "{v}"),
            other => panic!("{other:?}"),
        }
    }

    /// `--context-cap` is stored, shown and cleared by a set without it, and
    /// a cap above the model's window says which one counts.
    ///
    /// Falsified by a cap lost on the way, or a high one taken silently.
    #[tokio::test]
    async fn a_context_cap_round_trips() {
        let d = seeded().await;
        let c = test_caller();
        let window = argv(&["backend", "model", "set", "deepseek", "deepseek-flash", "--context-window", "500000"]);
        assert!(d.dispatch(&window, &c).await.is_ok());
        let set = |cap: &'static str| argv(&["character", "model", "set", "house", "deepseek/deepseek-flash", "--context-cap", cap]);
        let show = argv(&["character", "model", "show", "house"]);

        let r = d.dispatch(&set("272000"), &c).await;
        assert!(r.is_ok() && !r.message().contains("below the"), "{}", r.message());
        match d.dispatch(&show, &c).await {
            KjResult::Ok { message, data: Some(v), .. } => {
                assert!(message.contains("context_cap=272000"), "{message}");
                assert_eq!(v["context_cap"], 272_000);
            }
            other => panic!("{other:?}"),
        }
        let r = d.dispatch(&set("900000"), &c).await;
        assert!(r.is_ok() && r.message().contains("contexts take 500000"), "{}", r.message());
        assert!(!d.dispatch(&set("0"), &c).await.is_ok());
        assert!(d.dispatch(&argv(&["character", "model", "set", "house", "deepseek/deepseek-flash"]), &c).await.is_ok());
        match d.dispatch(&show, &c).await {
            KjResult::Ok { data: Some(v), .. } => assert!(v["context_cap"].is_null(), "{v}"),
            other => panic!("{other:?}"),
        }
    }

    /// A value outside the accepted set is refused, and the error names the
    /// accepted values; the model stays as it was.
    ///
    /// Falsified by an accepted bad value or an error without the choices.
    #[tokio::test]
    async fn an_invalid_response_shape_value_is_refused_naming_the_choices() {
        let d = seeded().await;
        for (flag, bad, accepted) in [
            ("--verbosity", "loud", ["low", "medium", "high"].as_slice()),
            ("--reasoning-summary", "full", ["none", "auto", "concise", "detailed"].as_slice()),
            ("--replay-phase", "yes", ["on", "off"].as_slice()),
        ] {
            let r = d.dispatch(&argv(&["character", "model", "set", "house", "deepseek/deepseek-flash", flag, bad]), &test_caller()).await;
            match r {
                KjResult::Err(m) => {
                    assert!(m.contains(bad), "{m}");
                    for a in accepted {
                        assert!(m.contains(a), "{flag}: the error names {a}: {m}");
                    }
                }
                other => panic!("{flag} {bad} must be refused: {other:?}"),
            }
        }
        let db = d.kernel_db().lock();
        let principal = db.get_character_by_name("house").unwrap().unwrap().principal_id;
        assert!(db.get_character_model(principal).unwrap().is_none(), "a refused set writes nothing");
    }

    #[tokio::test]
    async fn kernel_ships_no_factory_slots() {
        let d = seeded().await;
        match d.dispatch(&argv(&["character", "slot", "list", "house"]), &test_caller()).await {
            KjResult::Ok { data: Some(v), .. } => {
                assert!(v.as_array().unwrap().is_empty(), "slots are operator-configured");
            }
            other => panic!("{other:?}"),
        }
    }

    /// An empty listing names the slot roles a character takes, so its fix
    /// command is one `kj character slot set` accepts.
    ///
    /// Falsified by a listing that names a role the set refuses, or leaves one out.
    #[tokio::test]
    async fn an_empty_listing_names_every_slot_role() {
        let d = seeded().await;
        let r = d.dispatch(&argv(&["character", "slot", "list", "house"]), &test_caller()).await;
        let roles = crate::model_resolution::CHARACTER_SLOT_ROLES.join("|");
        assert!(
            r.message().contains(&format!("kj character slot set 'house' '{roles}' BACKEND/MODEL")),
            "{}",
            r.message()
        );
    }

    /// A slot write lands on the character and invents no value: a parameter
    /// the slot leaves unset stays unset until a context's slots are copied.
    ///
    /// Falsified by a slot write that fills `max_tokens` itself.
    #[tokio::test]
    async fn slot_set_writes_the_slot_and_fills_nothing_in() {
        let d = seeded().await;
        let r = d
            .dispatch(
                &argv(&[
                    "character", "slot", "set", "house", "distill", "anthropic/claude-opus-5", "--temperature", "0.3",
                ]),
                &test_caller(),
            )
            .await;
        assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");

        let db = d.kernel_db().lock();
        let house = db.get_character_by_name("house").unwrap().unwrap();
        let slot = db.get_character_slot(house.principal_id, "distill").unwrap().expect("written");
        assert_eq!(slot.model, "claude-opus-5");
        assert_eq!(slot.temperature, Some(0.3));
        assert_eq!(slot.max_tokens, None, "an unset slot parameter stays unset");
    }

    /// A model request slot with no `max_tokens` in the slot or the model's
    /// row says at write time that making a context will refuse.
    #[tokio::test]
    async fn slot_set_warns_when_no_max_tokens_will_reach_a_context() {
        let d = seeded().await;
        let c = test_caller();
        let set = |role: &'static str, extra: &[&'static str]| {
            let mut v = vec![
                "character", "slot", "set", "house", role, "anthropic/claude-opus-5",
            ];
            v.extend_from_slice(extra);
            argv(&v)
        };
        let bare = d.dispatch(&set("distill", &[]), &c).await;
        assert!(bare.message().contains("WARN") && bare.message().contains("no max_tokens"), "{}", bare.message());
        assert!(bare.message().contains("kj backend model set 'anthropic' 'claude-opus-5'"), "{}", bare.message());
        let sized = d.dispatch(&set("distill", &["--max-tokens", "4096"]), &c).await;
        assert!(!sized.message().contains("WARN"), "{}", sized.message());
        // A council server needs no max_tokens, by its backend's kind.
        let council_model = d.dispatch(&argv(&["character", "model", "set", "house", "nagaya/gemma"]), &c).await;
        assert!(council_model.is_ok() && !council_model.message().contains("WARN"), "{}", council_model.message());
    }

    /// A council server serves chat turns, so a `distill` slot may name one,
    /// with the `max_tokens` a distillation sends.
    ///
    /// Falsified by refusing a `distill` slot by its backend's kind.
    #[tokio::test]
    async fn slot_set_takes_a_distill_slot_on_a_council_server() {
        let d = seeded().await;
        let c = test_caller();
        let set = d.dispatch(&argv(&["character", "slot", "set", "house", "distill", "nagaya/gemma", "--max-tokens", "1024"]), &c).await;
        assert!(set.is_ok(), "{}", set.message());
        let db = d.kernel_db().lock();
        let house = db.get_character_by_name("house").unwrap().unwrap();
        let slot = db.get_character_slot(house.principal_id, "distill").unwrap().expect("the slot is written");
        assert_eq!((slot.model.as_str(), slot.max_tokens), ("gemma", Some(1024)));
    }

    #[tokio::test]
    async fn slot_set_refuses_an_unknown_backend_and_an_unknown_character() {
        let d = seeded().await;
        let c = test_caller();
        match d
            .dispatch(
                &argv(&["character", "slot", "set", "house", "distill", "nope/m"]),
                &c,
            )
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("backend 'nope' not found"), "{msg}"),
            other => panic!("{other:?}"),
        }
        match d
            .dispatch(
                &argv(&["character", "slot", "set", "ghost", "distill", "anthropic/m"]),
                &c,
            )
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("character 'ghost' not found"), "{msg}"),
            other => panic!("{other:?}"),
        }
    }

    /// `model set` writes the model and invents no value; `show` reads it
    /// back, structured; `unset` removes it and the second `unset` says there
    /// is none.
    #[tokio::test]
    async fn model_set_show_and_unset_round_trip() {
        let d = seeded().await;
        let c = test_caller();
        let none = d.dispatch(&argv(&["character", "model", "show", "house"]), &c).await;
        assert!(none.message().contains("has no model"), "{}", none.message());
        let KjResult::Ok { data: Some(v), .. } = &none else { panic!("{none:?}") };
        assert!(v.is_null(), "no model is null: {v}");

        let set = d
            .dispatch(
                &argv(&[
                    "character", "model", "set", "house", "anthropic/claude-opus-5",
                    "--temperature", "0.3",
                ]),
                &c,
            )
            .await;
        assert!(set.is_ok(), "{}", set.message());
        assert!(set.message().contains("WARN") && set.message().contains("no max_tokens"), "{}", set.message());
        let shown = d.dispatch(&argv(&["character", "model", "show", "house"]), &c).await;
        let KjResult::Ok { data: Some(v), .. } = &shown else { panic!("{shown:?}") };
        assert_eq!((v["backend"].as_str(), v["model"].as_str()), (Some("anthropic"), Some("claude-opus-5")));
        assert_eq!(v["temperature"], 0.3);
        assert!(v["max_tokens"].is_null(), "an unset parameter stays unset: {v}");

        assert!(d.dispatch(&argv(&["character", "model", "unset", "house"]), &c).await.is_ok());
        let again = d.dispatch(&argv(&["character", "model", "unset", "house"]), &c).await;
        assert!(matches!(&again, KjResult::Err(m) if m.contains("has no model")), "{again:?}");
    }

    /// `model hosted set` offers a hosted tool the model's backend runs;
    /// `model show` lists it, structured; moving the model to a backend that
    /// cannot run it is refused; `remove` takes it off, and a second
    /// `remove` says there is none.
    ///
    /// Falsified by a tool or option not written, a show that omits it, a
    /// model move that strands it, or a wire type the backend does not take
    /// accepted.
    #[tokio::test]
    async fn model_hosted_set_show_and_remove_round_trip() {
        let d = seeded().await;
        let c = test_caller();
        let run = |args: &'static [&'static str]| {
            let d = &d;
            let c = &c;
            async move { d.dispatch(&argv(args), c).await }
        };
        assert!(run(&["character", "model", "set", "house", "anthropic/claude-opus-5", "--max-tokens", "1024"]).await.is_ok());
        let set = run(&["character", "model", "hosted", "set", "house", "web_search", "--type", "web_search_20250305",
            "--max-uses", "3", "--allow-domain", "rust-lang.org"]).await;
        assert!(set.is_ok(), "{}", set.message());

        let shown = run(&["character", "model", "show", "house"]).await;
        assert!(shown.message().contains("web_search"), "{}", shown.message());
        let KjResult::Ok { data: Some(v), .. } = &shown else { panic!("{shown:?}") };
        assert_eq!(v["hosted"], serde_json::json!([{
            "name": "web_search", "wire_type": "web_search_20250305", "max_uses": 3,
            "allowed_domains": ["rust-lang.org"], "blocked_domains": [],
        }]));

        let moved = run(&["character", "model", "set", "house", "deepseek/deepseek-flash"]).await;
        assert!(matches!(&moved, KjResult::Err(m) if m.contains("web_search") && m.contains("hosted remove")), "{moved:?}");

        let old = run(&["character", "model", "hosted", "set", "house", "web_search", "--type", "web_search_19990101"]).await;
        assert!(matches!(&old, KjResult::Err(m) if m.contains("web_search_19990101")), "{old:?}");

        assert!(run(&["character", "model", "hosted", "remove", "house", "web_search"]).await.is_ok());
        let again = run(&["character", "model", "hosted", "remove", "house", "web_search"]).await;
        assert!(matches!(&again, KjResult::Err(m) if m.contains("no hosted tool web_search")), "{again:?}");
    }

    /// `model set --decide` stores the program path beside the other settings,
    /// `show` and its summary report it, and a `model set` without `--decide`
    /// clears it. A program needs a council backend and an absolute path.
    ///
    /// Falsified by a set that drops the flag, a show that omits it, or a
    /// second set that keeps the old program.
    #[tokio::test]
    async fn model_set_takes_and_clears_a_decision_program() {
        let d = seeded().await;
        let c = test_caller();
        let path = "/config/rc/musician/programs/bass-bars.json";
        let set = d.dispatch(&argv(&["character", "model", "set", "house", "nagaya/gemma", "--decide", path]), &c).await;
        assert!(set.is_ok(), "{}", set.message());
        let shown = d.dispatch(&argv(&["character", "model", "show", "house"]), &c).await;
        let KjResult::Ok { data: Some(v), message, .. } = &shown else { panic!("{shown:?}") };
        assert_eq!(v["decide"], path);
        assert!(message.contains(&format!("decide={path}")), "{message}");
        {
            let db = d.kernel_db().lock();
            let house = db.get_character_by_name("house").unwrap().unwrap();
            assert_eq!(db.get_character_model(house.principal_id).unwrap().unwrap().decide.as_deref(), Some(path));
        }

        let cleared = d.dispatch(&argv(&["character", "model", "set", "house", "nagaya/gemma"]), &c).await;
        assert!(cleared.is_ok(), "{}", cleared.message());
        let shown = d.dispatch(&argv(&["character", "model", "show", "house"]), &c).await;
        let KjResult::Ok { data: Some(v), message, .. } = &shown else { panic!("{shown:?}") };
        assert!(v["decide"].is_null(), "{v}");
        assert!(!message.contains("decide="), "{message}");

        let chat = d.dispatch(&argv(&["character", "model", "set", "house", "anthropic/claude-opus-5", "--decide", path]), &c).await;
        assert!(matches!(&chat, KjResult::Err(m) if m.contains("--decide needs a council backend") && m.contains("anthropic")), "{chat:?}");
        let relative = d.dispatch(&argv(&["character", "model", "set", "house", "nagaya/gemma", "--decide", "bass-bars.json"]), &c).await;
        assert!(matches!(&relative, KjResult::Err(m) if m.contains("absolute VFS path")), "{relative:?}");
    }

    /// `model set` shares `slot set`'s range checks and refuses an unknown
    /// backend, an unknown character, and a root.
    #[tokio::test]
    async fn model_set_refuses_bad_input_and_a_root() {
        let d = seeded().await;
        let c = test_caller();
        let bad_backend = d
            .dispatch(&argv(&["character", "model", "set", "house", "nope/m"]), &c)
            .await;
        assert!(matches!(&bad_backend, KjResult::Err(m) if m.contains("backend 'nope' not found")), "{bad_backend:?}");
        let ghost = d
            .dispatch(&argv(&["character", "model", "set", "ghost", "anthropic/m"]), &c)
            .await;
        assert!(matches!(&ghost, KjResult::Err(m) if m.contains("character 'ghost' not found")), "{ghost:?}");
        let hot = d
            .dispatch(
                &argv(&[
                    "character", "model", "set", "house", "anthropic/m", "--temperature", "9",
                ]),
                &c,
            )
            .await;
        assert!(matches!(&hot, KjResult::Err(m) if m.contains("temperature")), "{hot:?}");

        d.kernel_db()
            .lock()
            .insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: kaijutsu_types::PrincipalId::new(),
                name: "boss".into(),
                created_at: 0,
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                root: true,
            })
            .unwrap();
        let refused = d
            .dispatch(&argv(&["character", "model", "set", "boss", "anthropic/m"]), &c)
            .await;
        assert!(matches!(&refused, KjResult::Err(m) if m.contains("a root runs no model")), "{refused:?}");
    }

    /// A character with a model cannot become a root, since a root runs no
    /// model; unsetting the model first is the way through.
    #[tokio::test]
    async fn set_root_refuses_a_character_with_a_model() {
        let d = seeded().await;
        let c = test_caller();
        let set = d
            .dispatch(&argv(&["character", "model", "set", "house", "anthropic/m"]), &c)
            .await;
        assert!(set.is_ok(), "{set:?}");
        let refused = d.dispatch(&argv(&["character", "set", "house", "--root"]), &c).await;
        assert!(
            matches!(&refused, KjResult::Err(m) if m.contains("a root runs no model") && m.contains("kj character model unset 'house'")),
            "{refused:?}"
        );
        let sheet = d.kernel_db().lock().get_character_by_name("house").unwrap().unwrap();
        assert!(!sheet.root, "a refused set --root leaves the flag alone");
    }

    /// `create --model <backend>/<model>` writes the character and its model; a
    /// bad backend leaves no character; a value with no `/` refuses; a root
    /// refuses it.
    #[tokio::test]
    async fn create_with_a_model_is_all_or_nothing() {
        let d = seeded().await;
        let c = test_caller();
        let made = d
            .dispatch(&argv(&["character", "create", "worker", "--rc", "actor", "--model", "anthropic/claude-opus-5"]), &c)
            .await;
        assert!(made.is_ok(), "{}", made.message());
        {
            let db = d.kernel_db().lock();
            let worker = db.get_character_by_name("worker").unwrap().unwrap();
            assert_eq!(db.get_character_model(worker.principal_id).unwrap().unwrap().model, "claude-opus-5");
        }

        let bad = d
            .dispatch(&argv(&["character", "create", "ghost", "--rc", "actor", "--model", "nope/m"]), &c)
            .await;
        assert!(matches!(&bad, KjResult::Err(m) if m.contains("backend 'nope' not found")), "{bad:?}");
        assert!(d.kernel_db().lock().get_character_by_name("ghost").unwrap().is_none(), "a bad backend leaves no character");

        let half = d.dispatch(&argv(&["character", "create", "half", "--rc", "actor", "--model", "anthropic"]), &c).await;
        assert!(matches!(&half, KjResult::Err(m) if m.contains("<backend>/<model>")), "a value with no '/': {half:?}");
        assert!(d.kernel_db().lock().get_character_by_name("half").unwrap().is_none());

        let root = d
            .dispatch(&argv(&["character", "create", "boss", "--root", "--model", "anthropic/m"]), &c)
            .await;
        assert!(matches!(&root, KjResult::Err(m) if m.contains("a root runs no model")), "{root:?}");
        assert!(d.kernel_db().lock().get_character_by_name("boss").unwrap().is_none());
    }

    /// The value splits at the FIRST `/`, so a model id that holds a `/` stays
    /// whole: `anthropic/zai-org/GLM-5.3` is backend `anthropic`, model
    /// `zai-org/GLM-5.3`, for `create`, `model set` and `slot set`. Falsified
    /// by splitting at the last `/`.
    #[tokio::test]
    async fn a_model_id_may_hold_a_slash() {
        let d = seeded().await;
        let c = test_caller();
        let set = d.dispatch(&argv(&["character", "model", "set", "house", "anthropic/zai-org/GLM-5.3", "--max-tokens", "4096"]), &c).await;
        assert!(set.is_ok(), "{}", set.message());
        let slot = d.dispatch(&argv(&["character", "slot", "set", "house", "image", "nagaya/zai-org/GLM-5.3"]), &c).await;
        assert!(slot.is_ok(), "{}", slot.message());
        let made = d.dispatch(&argv(&["character", "create", "glm", "--rc", "actor", "--model", "anthropic/zai-org/GLM-5.3", "--max-tokens", "4096"]), &c).await;
        assert!(made.is_ok(), "{}", made.message());
        let db = d.kernel_db().lock();
        for name in ["house", "glm"] {
            let sheet = db.get_character_by_name(name).unwrap().unwrap();
            let model = db.get_character_model(sheet.principal_id).unwrap().unwrap();
            assert_eq!(model.model, "zai-org/GLM-5.3", "{name}");
        }
        let house = db.get_character_by_name("house").unwrap().unwrap();
        assert_eq!(db.get_character_slot(house.principal_id, "image").unwrap().unwrap().model, "zai-org/GLM-5.3");
    }

    /// A value with no `/`, or an empty half, refuses with the form and names
    /// where the parts are listed; nothing is written.
    #[tokio::test]
    async fn a_model_value_without_a_slash_refuses_with_the_form() {
        let d = seeded().await;
        let c = test_caller();
        for value in ["anthropic", "/claude", "anthropic/"] {
            for verb in [
                vec!["character", "model", "set", "house", value],
                vec!["character", "slot", "set", "house", "distill", value],
                vec!["character", "create", "fresh", "--rc", "actor", "--model", value],
            ] {
                match d.dispatch(&argv(&verb), &c).await {
                    KjResult::Err(m) => {
                        assert!(m.contains("<backend>/<model>"), "{verb:?}: {m}");
                        assert!(m.contains("kj backend list") && m.contains("kj models"), "{verb:?}: {m}");
                    }
                    other => panic!("{verb:?} must refuse, got {other:?}"),
                }
            }
        }
        let db = d.kernel_db().lock();
        let house = db.get_character_by_name("house").unwrap().unwrap();
        assert!(db.get_character_model(house.principal_id).unwrap().is_none());
        assert!(db.get_character_by_name("fresh").unwrap().is_none());
    }

    /// `kj character show` reports the model and keeps the slots apart as
    /// overrides; its data carries `model` as an object or null.
    #[tokio::test]
    async fn show_reports_the_model_and_the_slots() {
        let d = seeded().await;
        let c = test_caller();
        let bare = d.dispatch(&argv(&["character", "show", "house"]), &c).await;
        let KjResult::Ok { data: Some(v), .. } = &bare else { panic!("{bare:?}") };
        assert!(v["model"].is_null(), "{v}");

        d.dispatch(&argv(&["character", "model", "set", "house", "anthropic/claude-opus-5"]), &c).await;
        d.dispatch(&argv(&["character", "slot", "set", "house", "image", "nagaya/g"]), &c).await;
        let shown = d.dispatch(&argv(&["character", "show", "house"]), &c).await;
        let KjResult::Ok { data: Some(v), message, .. } = &shown else { panic!("{shown:?}") };
        assert_eq!(v["model"]["model"], "claude-opus-5");
        assert_eq!(v["slots"][0]["role"], "image");
        assert!(message.contains("Model:") && message.contains("anthropic/claude-opus-5"), "{message}");
        assert!(message.contains("image"), "{message}");
    }

    /// A retired character takes no new slots: nothing will make a context
    /// for it.
    #[tokio::test]
    async fn slot_set_refuses_a_retired_character() {
        let d = seeded().await;
        let c = test_caller();
        let confirmed = crate::kj::KjCaller { confirmed: true, ..test_caller() };
        let r = d.dispatch(&argv(&["character", "retire", "house"]), &confirmed).await;
        assert!(r.is_ok(), "{}", r.message());
        match d
            .dispatch(
                &argv(&["character", "slot", "set", "house", "distill", "anthropic/m"]),
                &c,
            )
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("retired"), "{msg}"),
            other => panic!("{other:?}"),
        }
    }

    /// A character's slots are `distill`, `gate`, and `describe`. `slot set` and `slot
    /// unset` refuse any other role and name the verb that holds it: `kj
    /// character model set` for `model`, the judge character for
    /// `judge`. Nothing is written for a refused role. A `gate` slot on a
    /// chat backend is accepted: it names the guardian.
    ///
    /// Falsified by accepting a role as a forward declaration, or by
    /// refusing a gate on a chat backend.
    #[tokio::test]
    async fn slot_set_takes_distill_and_gate_only() {
        let d = seeded().await;
        let c = test_caller();
        for verb in ["set", "unset"] {
            for role in ["coder", "choreographer", "model"] {
                let mut words = vec!["character", "slot", verb, "house", role];
                if verb == "set" {
                    words.push("deepseek/deepseek-v4-pro");
                }
                let r = d.dispatch(&argv(&words), &c).await;
                assert!(
                    matches!(&r, KjResult::Err(m) if m.contains("a character has one model")
                        && m.contains("kj character model set 'house' '<backend>/<model>'")),
                    "{verb} {role}: {r:?}"
                );
            }
            let mut words = vec!["character", "slot", verb, "house", "judge"];
            if verb == "set" {
                words.push("nagaya/gemma");
            }
            let r = d.dispatch(&argv(&words), &c).await;
            assert!(
                matches!(&r, KjResult::Err(m) if m.contains("the judge is a character") && m.contains("kj character model set judge")),
                "{verb} judge: {r:?}"
            );
        }
        let db = d.kernel_db().lock();
        let house = db.get_character_by_name("house").unwrap().unwrap();
        assert!(db.list_character_slots(house.principal_id).unwrap().is_empty(), "nothing was written");
        drop(db);
        let gate = d.dispatch(&argv(&["character", "slot", "set", "house", "gate", "anthropic/claude-opus-5"]), &c).await;
        assert!(
            matches!(&gate, KjResult::Err(m) if m.contains("no `gate` slot") && m.contains("--guardian")),
            "retired gate slot must be refused: {gate:?}"
        );
    }

    /// An `image` slot names the model that reads images for the character.
    /// Any backend kind may hold one, and a context made afterward copies it
    /// under role `image`.
    ///
    /// Falsified by leaving `image` out of the role allow-list.
    #[tokio::test]
    async fn slot_set_takes_an_image_slot() {
        let d = seeded().await;
        let c = test_caller();
        let set = d
            .dispatch(&argv(&["character", "slot", "set", "house", "image", "anthropic/claude-opus-5", "--max-tokens", "512"]), &c)
            .await;
        assert!(set.is_ok(), "{}", set.message());
        for media_role in ["audio", "video"] {
            let media_set = d
                .dispatch(&argv(&["character", "slot", "set", "house", media_role, "anthropic/claude-opus-5", "--max-tokens", "512"]), &c)
                .await;
            assert!(media_set.is_ok(), "{media_role}: {}", media_set.message());
        }
        let db = d.kernel_db().lock();
        let house = db.get_character_by_name("house").unwrap().unwrap();
        let slot = db.get_character_slot(house.principal_id, "image").unwrap().expect("the slot is written");
        assert_eq!((slot.model.as_str(), slot.max_tokens), ("claude-opus-5", Some(512)));
        assert!(db.get_character_slot(house.principal_id, "audio").unwrap().is_some());
        assert!(db.get_character_slot(house.principal_id, "video").unwrap().is_some());
    }

    #[tokio::test]
    async fn slot_tunables_are_range_checked_loudly() {
        let d = seeded().await;
        match d
            .dispatch(
                &argv(&[
                    "character", "slot", "set", "house", "distill", "anthropic/claude-opus-5", "--top-p", "1.5",
                ]),
                &test_caller(),
            )
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("top_p"), "{msg}"),
            other => panic!("out-of-range top_p must fail, not clamp: {other:?}"),
        }
    }

    /// The write-time inverted-budget WARN: a `thinking_budget` that meets or
    /// exceeds the effective `max_tokens` is only ever caught loudly (an Err)
    /// at request-build time (`llm/claude/build.rs::resolve_thinking`). That
    /// stays as it is; this says so earlier, in the write's own success
    /// message. Warn, not error: the write must still land.
    #[tokio::test]
    async fn slot_set_warns_when_thinking_budget_meets_or_exceeds_the_slots_max_tokens() {
        let d = seeded().await;
        let r = d
            .dispatch(
                &argv(&[
                    "character", "slot", "set", "house", "distill", "anthropic/claude-opus-5", "--max-tokens", "16384", "--thinking-budget", "20000",
                ]),
                &test_caller(),
            )
            .await;
        match r {
            KjResult::Ok { message, .. } => {
                assert!(
                    message.contains("WARN") && message.contains("thinking_budget"),
                    "success message must flag the inverted pair: {message}"
                );
                assert!(message.contains("20000"), "{message}");
                assert!(message.contains("16384"), "must name the resolved max_tokens, not just the raw knob: {message}");
            }
            other => panic!("the write must still land: {other:?}"),
        }
    }

    /// The check walks the same values a context copies: the model row's
    /// `max_tokens` stands in for the slot's, so a budget that fits the row is
    /// not flagged, and one that overflows a small row is.
    #[tokio::test]
    async fn slot_set_checks_the_budget_against_the_model_row() {
        let d = seeded().await;
        let c = test_caller();
        let slot = |budget: &'static str| {
            argv(&[
                "character", "slot", "set", "house", "distill", "anthropic/claude-opus-5", "--thinking-budget", budget,
            ])
        };
        let r = d
            .dispatch(&argv(&["backend", "model", "set", "anthropic", "claude-opus-5", "--max-tokens", "65536"]), &c)
            .await;
        assert!(r.is_ok(), "{}", r.message());
        let fits = d.dispatch(&slot("20000"), &c).await;
        assert!(fits.is_ok() && !fits.message().contains("WARN"), "the row's 65536 holds 20000: {}", fits.message());

        let r = d
            .dispatch(&argv(&["backend", "model", "set", "anthropic", "claude-opus-5", "--max-tokens", "8192"]), &c)
            .await;
        assert!(r.is_ok(), "{}", r.message());
        let overflows = d.dispatch(&slot("12000"), &c).await;
        assert!(
            overflows.message().contains("WARN") && overflows.message().contains("8192"),
            "the row's 8192 cannot hold 12000: {}",
            overflows.message()
        );
    }

    /// Same check against a small per-slot `--max-tokens`.
    #[tokio::test]
    async fn slot_set_warns_against_its_own_small_max_tokens() {
        let d = seeded().await;
        let r = d
            .dispatch(
                &argv(&[
                    "character", "slot", "set", "house", "distill", "anthropic/claude-opus-5", "--max-tokens", "1000", "--thinking-budget", "1500",
                ]),
                &test_caller(),
            )
            .await;
        match r {
            KjResult::Ok { message, .. } => {
                assert!(message.contains("WARN"), "{message}");
                assert!(message.contains("1500"), "{message}");
                assert!(message.contains("1000"), "{message}");
            }
            other => panic!("the write must still land: {other:?}"),
        }
    }

    #[tokio::test]
    async fn slot_set_still_lands_despite_the_warning() {
        // Warn, not error: the slot must show the write took, even
        // though the pair is inverted.
        let d = seeded().await;
        d.dispatch(
            &argv(&[
                "character", "slot", "set", "house", "distill", "anthropic/claude-opus-5", "--max-tokens", "16384", "--thinking-budget", "20000",
            ]),
            &test_caller(),
        )
        .await;
        let db = d.kernel_db().lock();
        let house = db.get_character_by_name("house").unwrap().unwrap();
        let slot = db.get_character_slot(house.principal_id, "distill").unwrap().expect("write must still land");
        assert_eq!(slot.thinking_budget, Some(20000));
    }

    #[tokio::test]
    async fn slot_set_does_not_warn_when_the_pair_is_sane() {
        let d = seeded().await;
        let r = d
            .dispatch(
                &argv(&[
                    "character", "slot", "set", "house", "distill", "anthropic/claude-opus-5", "--max-tokens", "4096", "--thinking-budget", "1000",
                ]),
                &test_caller(),
            )
            .await;
        match r {
            KjResult::Ok { message, .. } => {
                assert!(!message.contains("WARN"), "should not warn: {message}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// `unset` removes one role and says so when the role is absent; `list`
    /// shows what is left.
    #[tokio::test]
    async fn slot_unset_removes_one_role_and_list_shows_the_rest() {
        let d = seeded().await;
        let c = test_caller();
        for (role, model) in [("distill", "anthropic/claude-opus-5"), ("image", "nagaya/gemma")] {
            let r = d
                .dispatch(&argv(&["character", "slot", "set", "house", role, model, "--max-tokens", "4096"]), &c)
                .await;
            assert!(r.is_ok(), "{}", r.message());
        }
        let removed = d.dispatch(&argv(&["character", "slot", "unset", "house", "distill"]), &c).await;
        assert!(removed.is_ok(), "{}", removed.message());
        let again = d.dispatch(&argv(&["character", "slot", "unset", "house", "distill"]), &c).await;
        assert!(!again.is_ok() && again.message().contains("no slot for 'distill'"), "{}", again.message());
        let listed = d.dispatch(&argv(&["character", "slot", "list", "house"]), &c).await;
        assert!(listed.message().contains("image") && !listed.message().contains("distill"), "{}", listed.message());
    }

    #[tokio::test]
    async fn council_decide_model_resolves_without_max_tokens() {
        let d = seeded().await;
        let c = test_caller();
        d.kernel()
            .vfs()
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;
        let db_arc = d.kernel_db().clone();
        let (ctx, char_id) = {
            let db = db_arc.lock();
            let b_id = db.get_backend_by_name("nagaya").unwrap().unwrap().backend_id;
            let char_id = kaijutsu_types::PrincipalId::new();
            db.insert_character(&crate::kernel_db::CharacterRow {
                principal_id: char_id,
                name: "omni-bass".into(),
                rc_dir: Some("musician".into()),
                created_at: 0,
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                console_ctx: None,
                mcp_hub_ctx: None,
                root: false,
            })
            .unwrap();
            db.set_character_model(&CharacterModelRow {
                principal_id: char_id,
                backend_id: b_id,
                model: "lfm3-omni".into(),
                max_tokens: None,
                temperature: Some(0.4),
                top_p: None,
                effort: None,
                thinking_budget: None,
                thinking_style: None,
                decide: Some("/config/rc/musician/programs/bass-bars.json".into()),
                preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
            })
            .unwrap();
            let ctx = kaijutsu_types::ContextId::new();
            let ws = db.get_or_create_default_workspace(char_id).unwrap();
            db.insert_context_with_document(
                &crate::ContextRow {
                    context_id: ctx,
                    label: Some("omni-test".into()),
                    system_prompt: None,
                    context_state: kaijutsu_types::ContextState::Live,
                    created_at: 0,
                    created_by: char_id,
                    forked_from: None,
                    fork_kind: None,
                    archived_at: None,
                    workspace_id: None,
                    preset_id: None,
                    concluded_at: None,
                    last_activity_at: None,
                    promoted_at: None,
                    pinned_slot: None,
                    demoted_at: None,
                    paused_at: None,
                    origin_host: None,
                    performer: None,
                    supervisor_ctx: None,
                    persona: None, board_id: None,
                },
                ws,
            )
            .unwrap();
            db.update_performer(ctx, Some(char_id)).unwrap();
            (ctx, char_id)
        };
        let _ = (c, char_id);
        let lookup = crate::model_resolution::context_model(&db_arc.lock(), ctx).unwrap();
        let model = lookup.into_model().expect("--decide council model must resolve without max_tokens");
        assert_eq!(model.max_tokens, None);
        assert_eq!(
            model.tunables.decide.as_deref(),
            Some("/config/rc/musician/programs/bass-bars.json")
        );
    }

    /// The old verb is gone, not aliased.
    #[tokio::test]
    async fn kj_cast_is_gone() {
        let d = seeded().await;
        let r = d.dispatch(&argv(&["cast", "list"]), &test_caller()).await;
        assert!(!r.is_ok(), "`kj cast` must be unknown: {}", r.message());
    }
}
