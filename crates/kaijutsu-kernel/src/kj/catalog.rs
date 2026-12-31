//! A read-only projection of configured model metadata, not a provider inventory.

use std::collections::{BTreeSet, HashMap, HashSet};

use clap::{Parser, Subcommand};
use kaijutsu_types::BackendId;
use serde_json::{Value, json};

use crate::kernel_db::{
    BackendModelRow, BackendRow, CharacterModelRow, CharacterRow, CharacterSlotRow, KernelDb,
    KernelDbResult, ModelPriceRow, ModelTunablesRow,
};
use crate::llm::BackendKind;
use crate::model_resolution::{DISTILL, MODEL};

use super::effect::{Classify, Effect};
use super::gate_policy::{self, GateConfig};
use super::{KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "catalog",
    about = "Audit stored model configuration without contacting providers.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct CatalogArgs {
    #[command(subcommand)]
    command: CatalogCommand,
}

#[derive(Subcommand, Debug)]
enum CatalogCommand {
    /// Report backend limits, pinned model metadata, character bindings, judging protection, and current prices.
    #[command(after_help = concat!(
        "Use `kj catalog audit --json` for the full report, or `kj catalog audit --model 'local/small' --json` ",
        "to show one model, its backend, and characters with matching bindings. An exact filter with no match is refused.\n\n",
        "An unpinned model has no local metadata row; provider availability is not checked. ",
        "Prices are integer micro-dollars per million tokens. A null price means no price is in force; zero is explicit. ",
        "Limits are configured values, not live endpoint measurements. Bindings describe character settings, not existing contexts."
    ))]
    Audit {
        /// Only report this exact backend name and model ID; aliases are not expanded.
        #[arg(long, value_name = "BACKEND/MODEL", value_parser = model_pair)]
        model: Option<(String, String)>,
    },
}

fn model_pair(text: &str) -> Result<(String, String), &'static str> {
    match text.split_once('/') {
        Some((backend, model)) if !backend.is_empty() && !model.is_empty() => {
            Ok((backend.into(), model.into()))
        }
        _ => Err("expected a backend name and model ID separated by '/'."),
    }
}

impl Classify for CatalogArgs {
    fn effect(&self) -> Effect {
        match self.command {
            CatalogCommand::Audit { .. } => Effect::Read,
        }
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_catalog(&self, argv: &[String]) -> KjResult {
        // Shell rendering consumes --json. Direct argv callers get the same
        // report and can pass it too.
        let mut argv = argv.to_vec();
        super::parse::strip_flag(&mut argv, &["--json"]);
        let args = match super::parse_or_help::<CatalogArgs>("catalog", &argv) {
            Ok(args) => args,
            Err(result) => return result,
        };
        let CatalogCommand::Audit { model } = args.command;
        let gate = match gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await {
            Ok(gate) => gate,
            Err(_) => return KjResult::Err("kj catalog audit: cannot read judging configuration".into()),
        };
        let db = self.kernel_db().clone();
        let task = tokio::task::spawn_blocking(move || {
            let target = model.as_ref().map(|(backend, model)| (backend.as_str(), model.as_str()));
            let references = judging_references(&gate);
            let configured: Vec<_> = references.iter().map(|(name, _)| name.clone()).collect();
            let snapshot = {
                let db = db.lock();
                AuditSnapshot::read(&db, &configured, target)
            };
            // Sorting, projecting, and rendering the owned snapshot don't need
            // the shared connection and can still take time on a large catalog.
            match snapshot {
                Ok(snapshot) => match report(snapshot, references, target) {
                    Some(data) => KjResult::ok_with_data(data.to_string(), data),
                    None => KjResult::Err("kj catalog audit: no catalog entry for the exact backend/model".into()),
                },
                Err(_) => KjResult::Err("kj catalog audit: cannot read stored catalog".into()),
            }
        });
        task.await.unwrap_or_else(|_| KjResult::Err("kj catalog audit: audit worker did not complete".into()))
    }
}

type ModelKey = (BackendId, String);
type JudgingReferences = BTreeSet<(String, &'static str)>;

struct SheetSnapshot {
    sheet: CharacterRow,
    primary: Option<CharacterModelRow>,
    slots: Vec<CharacterSlotRow>,
}

struct AuditSnapshot {
    at: i64,
    backends: Vec<BackendRow>,
    pinned: Vec<BackendModelRow>,
    protected: HashSet<ModelKey>,
    sheets: Vec<SheetSnapshot>,
    current_prices: Vec<ModelPriceRow>,
}

impl AuditSnapshot {
    fn read(db: &KernelDb, configured: &[String], target: Option<(&str, &str)>) -> KernelDbResult<Self> {
        let at = kaijutsu_types::now_millis() as i64;
        let backends = match target {
            Some((name, _)) => db.get_backend_by_name(name)?.into_iter().collect(),
            None => db.list_backends()?,
        };
        let mut pinned = Vec::new();
        for backend in &backends {
            pinned.extend(db.list_backend_models(backend.backend_id)?);
        }
        let protected = match target {
            None => db.protected_models(configured)?,
            Some((_, model)) => {
                let mut models = HashSet::new();
                if let Some(backend) = backends.first()
                    && db.judge_using_model(backend.backend_id, model, configured)?.is_some()
                {
                    models.insert((backend.backend_id, model.to_string()));
                }
                models
            }
        };
        let mut sheets = Vec::new();
        if target.is_none() || !backends.is_empty() {
            for sheet in db.list_characters(true)? {
                let (primary, slots) = if sheet.retired_at.is_none() {
                    (db.get_character_model(sheet.principal_id)?, db.list_character_slots(sheet.principal_id)?)
                } else {
                    (None, Vec::new())
                };
                sheets.push(SheetSnapshot { sheet, primary, slots });
            }
        }
        let current_prices = match target {
            Some((backend, model)) => db.effective_model_price(backend, model, at)?.into_iter().collect(),
            None => db.effective_model_prices(at)?,
        };
        Ok(Self { at, backends, pinned, protected, sheets, current_prices })
    }
}

fn judging_references(gate: &GateConfig) -> JudgingReferences {
    let mut references: JudgingReferences = gate.referenced_guardian_characters().into_iter()
        .map(|(_, name)| (name, "guardian"))
        .collect();
    references.extend(gate.councils().into_iter().filter_map(|c| c.judge).map(|name| (name, "council_judge")));
    references
}

fn report(snapshot: AuditSnapshot, references: JudgingReferences, target: Option<(&str, &str)>) -> Option<Value> {
    let AuditSnapshot { at, backends, pinned, protected, sheets, current_prices } = snapshot;
    let backend_by_id: HashMap<_, _> = backends.iter().map(|b| (b.backend_id, b)).collect();
    let id_by_name: HashMap<_, _> = backends.iter().map(|b| (b.name.as_str(), b.backend_id)).collect();
    let target_id = target.and_then(|(name, _)| id_by_name.get(name).copied());
    let selected = |id, model: &str| target.is_none_or(|(_, name)| target_id == Some(id) && name == model);

    let backend_data: Vec<_> = backends.iter().map(|backend| json!({
        "name": backend.name,
        "kind": backend.kind,
        "request_timeout_secs": backend.request_timeout_secs,
        "idle_timeout_secs": backend.idle_timeout_secs,
        "max_concurrent": backend.max_concurrent,
    })).collect();
    let mut models: HashMap<ModelKey, Option<BackendModelRow>> = pinned.into_iter()
        .filter(|row| selected(row.backend_id, &row.model_id))
        .map(|row| ((row.backend_id, row.model_id.clone()), Some(row)))
        .collect();
    // A live judging context can still hold an unpinned model after its
    // character changes models. Keep the pair without exposing its context.
    for key in &protected {
        models.entry(key.clone()).or_default();
    }

    let mut characters = Vec::new();
    let mut matching_characters = BTreeSet::new();
    for SheetSnapshot { sheet, primary, slots } in &sheets {
        let mut bindings = Vec::new();
        if let Some(row) = primary
            && selected(row.backend_id, &row.model)
        {
            let backend = backend_by_id.get(&row.backend_id);
            let name = backend.map(|b| b.name.as_str());
            let own = ModelTunablesRow::from(row);
            let pinned = models.entry((row.backend_id, row.model.clone())).or_default().as_ref();
            bindings.push(binding_data(MODEL, "character_model", name, &row.model, &own, row.context_cap, pinned));
            // Standard native copy: distill falls back to the primary model
            // only if no explicit distill slot wins, and carries no model-only settings.
            if !sheet.root && !slots.iter().any(|slot| slot.role == DISTILL)
                && backend.and_then(|b| BackendKind::parse(&b.kind).ok()).is_some_and(BackendKind::runs_chat_turns)
            {
                bindings.push(binding_data(DISTILL, "model_fallback", name, &row.model, &own, None, pinned));
            }
        }
        for row in slots.iter().filter(|s| selected(s.backend_id, &s.model)) {
            let backend = backend_by_id.get(&row.backend_id).map(|b| b.name.as_str());
            let pinned = models.entry((row.backend_id, row.model.clone())).or_default().as_ref();
            bindings.push(binding_data(&row.role, "character_slot", backend, &row.model, &ModelTunablesRow::from(row), None, pinned));
        }
        if !bindings.is_empty() {
            matching_characters.insert(sheet.name.as_str());
            characters.push(json!({ "name": sheet.name, "bindings": bindings }));
        }
    }
    let retired_by_name: HashMap<_, _> = sheets.iter()
        .map(|s| (s.sheet.name.as_str(), s.sheet.retired_at.is_some()))
        .collect();
    let judging_references: Vec<_> = references.into_iter()
        .filter(|(name, _)| target.is_none() || matching_characters.contains(name.as_str()))
        .map(|(name, role)| {
            let status = match retired_by_name.get(name.as_str()) {
                None => "missing",
                Some(true) => "retired",
                Some(false) => "live",
            };
            json!({ "character": name, "role": role, "status": status })
        })
        .collect();

    let mut prices = HashMap::new();
    let mut model_data = Vec::new();
    for price in current_prices {
        match id_by_name.get(price.provider.as_str()) {
            Some(&id) => {
                let key = (id, price.model.clone());
                models.entry(key.clone()).or_default();
                prices.insert(key, price);
            }
            None => model_data.push(model_data_row(Some(&price.provider), false, &price.model, None, Some(&price), false)),
        }
    }
    for (key, row) in &models {
        let (backend_id, model) = key;
        let backend = backend_by_id.get(backend_id).map(|b| b.name.as_str());
        model_data.push(model_data_row(backend, backend.is_some(), model, row.as_ref(), prices.get(key), protected.contains(key)));
    }
    if target.is_some() && model_data.is_empty() {
        return None;
    }
    model_data.sort_by(|a, b| (a["backend"].as_str(), a["model"].as_str()).cmp(&(b["backend"].as_str(), b["model"].as_str())));

    Some(json!({
        "schema_version": 1,
        "as_of_ms": at,
        "price_unit": "micro_usd_per_million_tokens",
        "backends": backend_data,
        "models": model_data,
        "characters": characters,
        "judging_references": judging_references,
    }))
}

fn model_data_row(
    backend: Option<&str>, backend_exists: bool, model: &str, row: Option<&BackendModelRow>,
    price: Option<&ModelPriceRow>, protected: bool,
) -> Value {
    let status = if !backend_exists {
        "missing_backend"
    } else if row.is_some() {
        "pinned"
    } else {
        "unpinned"
    };
    json!({
        "backend": backend,
        "model": model,
        "metadata_status": status,
        "context_window": row.and_then(|r| r.context_window),
        "tunables": row.map(|r| tunables(&r.tunables)),
        "price": price.map(|p| json!({
            "input": p.input,
            "output": p.output,
            "cache_read": p.cache_read,
            "cache_write_5m": p.cache_write_5m,
            "cache_write_1h": p.cache_write_1h,
        })),
        "protected": protected,
    })
}

fn binding_data(
    role: &str, source: &str, backend: Option<&str>, model: &str, own: &ModelTunablesRow,
    cap: Option<i64>, pinned: Option<&BackendModelRow>,
) -> Value {
    let defaults = pinned.map(|r| &r.tunables);
    let inherited = ModelTunablesRow {
        max_tokens: defaults.filter(|_| own.max_tokens.is_none()).and_then(|t| t.max_tokens),
        temperature: defaults.filter(|_| own.temperature.is_none()).and_then(|t| t.temperature),
        top_p: defaults.filter(|_| own.top_p.is_none()).and_then(|t| t.top_p),
        effort: defaults.filter(|_| own.effort.is_none()).and_then(|t| t.effort.clone()),
        thinking_budget: defaults.filter(|_| own.thinking_budget.is_none()).and_then(|t| t.thinking_budget),
        thinking_style: defaults.filter(|_| own.thinking_style.is_none()).and_then(|t| t.thinking_style.clone()),
    };
    json!({
        "role": role,
        "source": source,
        "backend": backend,
        "model": model,
        "explicit_tunables": tunables(own),
        "inherited_tunables": tunables(&inherited),
        "context_cap": cap,
        "effective_context_window": pinned.and_then(|r| r.context_window).into_iter().chain(cap).min(),
    })
}

fn tunables(t: &ModelTunablesRow) -> Value {
    json!({
        "max_tokens": t.max_tokens,
        "temperature": t.temperature,
        "top_p": t.top_p,
        "effort": t.effort,
        "thinking_budget": t.thinking_budget,
        "thinking_style": t.thinking_style,
    })
}
