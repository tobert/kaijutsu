//! Schema validation, strict duplicate-rejecting JSON parsing, and logical
//! request digests for offline `kj decide` planning and scoring.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::llm::decisions::Choice;

pub const DECIDE_VERSION: u32 = 1;
pub const MAX_INPUT_BYTES: usize = 64 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 32;
pub const MAX_AXIS_LEN: usize = 64;
pub const MAX_CELLS: usize = 512;
pub const RESERVED_DIRECT_ID: &str = "$direct";

/// Parsed `<backend>/<provider_model>` reference split at the first `/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelSpec {
    pub model: String,
    pub backend: String,
    pub provider_model: String,
}

/// One named prompt variant in a v1 comparison suite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Variant {
    pub id: String,
    pub question: String,
}

/// One inert state case in a v1 comparison suite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub expected: Option<String>,
}

/// A v1 offline comparison suite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    pub version: u32,
    pub models: Vec<String>,
    pub options: BTreeMap<String, String>,
    pub variants: Vec<Variant>,
    pub cases: Vec<Case>,
}

/// One planned request cell emitted by `kj decide compare --dry-run --cell '<N>'`
/// and accepted by `kj decide ask --dry-run --cell-json '<cell>'`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellRequest {
    pub version: u32,
    pub model: String,
    pub variant_id: String,
    pub case_id: String,
    pub state: String,
    pub question: String,
    pub options: BTreeMap<String, String>,
    pub digest: String,
}

/// A validated suite alongside parsed model specs and enumerated cells in
/// `(model, variant, case)` input order.
#[derive(Debug, Clone)]
pub struct ValidatedSuite {
    pub suite: Suite,
    pub models: Vec<ModelSpec>,
    pub cells: Vec<CellRequest>,
    pub logical_bytes: Vec<usize>,
    pub labeled_cases: usize,
    pub unlabeled_cases: usize,
}

/// Parse JSON while rejecting duplicate object keys at every nesting depth
/// before constructing any map, enforcing `MAX_INPUT_BYTES`, and rejecting
/// trailing non-whitespace tokens.
pub fn parse_json_strict(raw: &str, label: &str) -> Result<serde_json::Value, String> {
    if raw.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "{label} is {} bytes, over the {MAX_INPUT_BYTES}-byte (64 KiB) limit; nothing was run",
            raw.len()
        ));
    }
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let value = StrictValue { path: "$" }
        .deserialize(&mut deserializer)
        .map_err(|e| format!("invalid {label}: {e}"))?;
    deserializer
        .end()
        .map_err(|e| format!("invalid {label}: trailing data: {e}"))?;
    Ok(value)
}

/// Deserialize a strictly typed struct from raw JSON after recursive
/// duplicate-key and input-size validation.
pub fn parse_typed_strict<T: for<'de> Deserialize<'de>>(raw: &str, label: &str) -> Result<T, String> {
    let value = parse_json_strict(raw, label)?;
    serde_json::from_value(value).map_err(|e| format!("invalid {label}: {e}"))
}

struct StrictValue<'a> {
    path: &'a str,
}

impl<'de> DeserializeSeed<'de> for StrictValue<'_> {
    type Value = serde_json::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(StrictVisitor { path: self.path })
    }
}

struct StrictVisitor<'a> {
    path: &'a str,
}

impl<'de> Visitor<'de> for StrictVisitor<'_> {
    type Value = serde_json::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(v.into()))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        serde_json::Number::from_f64(v)
            .map(serde_json::Value::Number)
            .ok_or_else(|| E::custom("non-finite JSON number"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(serde_json::Value::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(serde_json::Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        StrictValue { path: self.path }.deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        let mut idx = 0usize;
        while let Some(item) = {
            let child_path = format!("{}[{idx}]", self.path);
            seq.next_element_seed(StrictValue { path: &child_path })?
        } {
            items.push(item);
            idx += 1;
        }
        Ok(serde_json::Value::Array(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seen = HashSet::new();
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate JSON key {key:?} at {}",
                    self.path
                )));
            }
            let child_path = format!("{}.{}", self.path, key);
            let value = map.next_value_seed(StrictValue { path: &child_path })?;
            out.insert(key, value);
        }
        Ok(serde_json::Value::Object(out))
    }
}

/// Validate and split `<backend>/<provider_model>` at the first `/`.
pub fn parse_model(raw: &str) -> Result<ModelSpec, String> {
    if raw.is_empty() {
        return Err("model must not be empty; expected <backend>/<model>".into());
    }
    if raw.trim() != raw {
        return Err(format!("model {raw:?} must not have surrounding whitespace"));
    }
    if raw.chars().any(char::is_control) {
        return Err(format!("model {raw:?} must not contain control characters"));
    }
    let Some((backend, provider_model)) = raw.split_once('/') else {
        return Err(format!(
            "model {raw:?} must include '/' to separate <backend>/<model>, such as jev/typesafe/jev-1.13"
        ));
    };
    if backend.is_empty() || backend.trim() != backend || backend.chars().any(char::is_whitespace) {
        return Err(format!(
            "model {raw:?} has invalid backend name {backend:?}; expected <backend>/<model>"
        ));
    }
    if provider_model.is_empty() || provider_model.trim() != provider_model {
        return Err(format!(
            "model {raw:?} has invalid provider model {provider_model:?}; expected <backend>/<model>"
        ));
    }
    Ok(ModelSpec {
        model: raw.to_string(),
        backend: backend.to_string(),
        provider_model: provider_model.to_string(),
    })
}

/// Validate a case-sensitive identifier with no surrounding whitespace or control characters.
pub fn validate_id(raw: &str, kind: &str, allow_reserved_direct: bool) -> Result<(), String> {
    if raw.is_empty() {
        return Err(format!("{kind} must not be empty"));
    }
    if raw.trim() != raw {
        return Err(format!("{kind} {raw:?} must not have surrounding whitespace"));
    }
    if raw.chars().any(char::is_control) {
        return Err(format!("{kind} {raw:?} must not contain control characters"));
    }
    if !allow_reserved_direct && raw == RESERVED_DIRECT_ID {
        return Err(format!(
            "{kind} {RESERVED_DIRECT_ID:?} is reserved for direct `kj decide ask` flags"
        ));
    }
    Ok(())
}

/// Validate text preserved verbatim (`state`, `question`, option meanings):
/// reject empty or whitespace-only text without trimming.
pub fn validate_text(raw: &str, kind: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err(format!("{kind} must not be empty or whitespace-only"));
    }
    Ok(())
}

/// Validate an option label (case-sensitive, nonempty, no surrounding whitespace or control chars).
pub fn validate_option_label(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("option label must not be empty".into());
    }
    if raw.trim() != raw {
        return Err(format!("option label {raw:?} must not have surrounding whitespace"));
    }
    if raw.chars().any(char::is_control) {
        return Err(format!("option label {raw:?} must not contain control characters"));
    }
    Ok(())
}

/// Parse repeated `--option LABEL=MEANING` arguments, rejecting duplicate exact
/// and whitespace-normalized labels before inserting into a map.
pub fn parse_cli_options(raw_options: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut seen_exact = HashSet::new();
    let mut seen_normalized = HashSet::new();
    let mut entries = Vec::with_capacity(raw_options.len());
    for entry in raw_options {
        let Some((label, meaning)) = entry.split_once('=') else {
            return Err(format!(
                "option {entry:?} must be LABEL=MEANING, such as --option 'on=lit'"
            ));
        };
        let normalized = label.trim();
        if normalized.is_empty() {
            return Err(format!("option {entry:?} has an empty label"));
        }
        if !seen_exact.insert(label.to_string()) || !seen_normalized.insert(normalized.to_string()) {
            return Err(format!("duplicate option label {normalized:?}"));
        }
        validate_option_label(label)?;
        validate_text(meaning, &format!("option {label:?} meaning"))?;
        entries.push((label.to_string(), meaning.to_string()));
    }
    if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&entries.len()) {
        return Err(format!(
            "options must contain {MIN_OPTIONS} to {MAX_OPTIONS} entries, got {}",
            entries.len()
        ));
    }
    let mut map = BTreeMap::new();
    for (label, meaning) in entries {
        map.insert(label, meaning);
    }
    Ok(map)
}

/// Validate a suite or cell option map and cross-check it with the shared
/// Decisions `Choice` validator.
pub fn validate_options_map(options: &BTreeMap<String, String>, question: &str) -> Result<(), String> {
    if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&options.len()) {
        return Err(format!(
            "options must contain {MIN_OPTIONS} to {MAX_OPTIONS} entries, got {}",
            options.len()
        ));
    }
    let mut seen_normalized = HashSet::new();
    for (label, meaning) in options {
        let normalized = label.trim();
        if normalized.is_empty() {
            return Err(format!("option label {label:?} must not be empty"));
        }
        if !seen_normalized.insert(normalized.to_string()) {
            return Err(format!("duplicate normalized option label {normalized:?}"));
        }
        validate_option_label(label)?;
        validate_text(meaning, &format!("option {label:?} meaning"))?;
    }
    build_choice(question, options).validate("q").map_err(|e| e.to_string())
}

/// Construct the shared Decisions `Choice` for a question and validated options.
pub fn build_choice(question: &str, options: &BTreeMap<String, String>) -> Choice {
    Choice::new(
        question.to_string(),
        options.iter().map(|(label, meaning)| (label.as_str(), meaning.as_str())),
    )
}

/// Canonical compact UTF-8 JSON `[1,model,state,question,options]` with
/// lexicographically sorted option keys (`BTreeMap`).
pub fn canonical_logical_payload(
    model: &str,
    state: &str,
    question: &str,
    options: &BTreeMap<String, String>,
) -> Result<String, String> {
    serde_json::to_string(&(DECIDE_VERSION, model, state, question, options))
        .map_err(|e| format!("could not serialize logical request: {e}"))
}

/// Logical correlation digest (`sha256:<64-hex>`) over the compact UTF-8 JSON
/// `[1,model,state,question,options]` with sorted option keys.
///
/// This correlates records across `compare`, `ask`, and `report`. It does
/// not include expected labels, case IDs, variant IDs, other variants, or
/// previous answers; it is neither a wire body hash nor response authentication.
pub fn logical_digest(
    model: &str,
    state: &str,
    question: &str,
    options: &BTreeMap<String, String>,
) -> Result<String, String> {
    let payload = canonical_logical_payload(model, state, question, options)?;
    Ok(crate::council::programs::sha256_of(payload.as_bytes()))
}

impl Suite {
    /// Validate a v1 suite and enumerate cells in `(model, variant, case)` order.
    pub fn validate(&self) -> Result<ValidatedSuite, String> {
        if self.version != DECIDE_VERSION {
            return Err(format!(
                "unsupported suite version {}; expected {DECIDE_VERSION}",
                self.version
            ));
        }
        if self.models.is_empty() || self.models.len() > MAX_AXIS_LEN {
            return Err(format!(
                "suite models must contain 1 to {MAX_AXIS_LEN} entries, got {}",
                self.models.len()
            ));
        }
        if self.variants.is_empty() || self.variants.len() > MAX_AXIS_LEN {
            return Err(format!(
                "suite variants must contain 1 to {MAX_AXIS_LEN} entries, got {}",
                self.variants.len()
            ));
        }
        if self.cases.is_empty() || self.cases.len() > MAX_AXIS_LEN {
            return Err(format!(
                "suite cases must contain 1 to {MAX_AXIS_LEN} entries, got {}",
                self.cases.len()
            ));
        }
        let total_cells = self
            .models
            .len()
            .checked_mul(self.variants.len())
            .and_then(|n| n.checked_mul(self.cases.len()))
            .ok_or_else(|| "suite cell count overflowed".to_string())?;
        if total_cells > MAX_CELLS {
            return Err(format!(
                "suite plans {total_cells} cells ({}x{}x{}), over the {MAX_CELLS}-cell limit",
                self.models.len(),
                self.variants.len(),
                self.cases.len()
            ));
        }

        let mut seen_models = HashSet::new();
        let mut models = Vec::with_capacity(self.models.len());
        for raw_model in &self.models {
            let spec = parse_model(raw_model)?;
            if !seen_models.insert(raw_model.clone()) {
                return Err(format!("duplicate model {raw_model:?} in suite"));
            }
            models.push(spec);
        }

        let mut seen_variants = HashSet::new();
        for variant in &self.variants {
            validate_id(&variant.id, "variant id", false)?;
            if !seen_variants.insert(variant.id.clone()) {
                return Err(format!("duplicate variant id {:?} in suite", variant.id));
            }
            validate_text(&variant.question, &format!("variant {:?} question", variant.id))?;
        }

        // Validate shared options against the first variant's validated question
        // (and Choice::validate checks question non-blankness for each variant below).
        validate_options_map(&self.options, &self.variants[0].question)?;
        for variant in &self.variants {
            build_choice(&variant.question, &self.options)
                .validate(&variant.id)
                .map_err(|e| e.to_string())?;
        }

        let mut seen_cases = HashSet::new();
        let mut labeled_cases = 0usize;
        let mut unlabeled_cases = 0usize;
        for case in &self.cases {
            validate_id(&case.id, "case id", false)?;
            if !seen_cases.insert(case.id.clone()) {
                return Err(format!("duplicate case id {:?} in suite", case.id));
            }
            validate_text(&case.state, &format!("case {:?} state", case.id))?;
            match &case.expected {
                Some(exp) => {
                    validate_option_label(exp)
                        .map_err(|e| format!("case {:?} expected label invalid: {e}", case.id))?;
                    if !self.options.contains_key(exp) {
                        return Err(format!(
                            "case {:?} expects label {exp:?}, which is not in suite options",
                            case.id
                        ));
                    }
                    labeled_cases += 1;
                }
                None => unlabeled_cases += 1,
            }
        }

        let mut cells = Vec::with_capacity(total_cells);
        let mut logical_bytes = Vec::with_capacity(total_cells);
        for spec in &models {
            for variant in &self.variants {
                for case in &self.cases {
                    let payload = canonical_logical_payload(
                        &spec.model,
                        &case.state,
                        &variant.question,
                        &self.options,
                    )?;
                    let digest = crate::council::programs::sha256_of(payload.as_bytes());
                    logical_bytes.push(payload.len());
                    cells.push(CellRequest {
                        version: DECIDE_VERSION,
                        model: spec.model.clone(),
                        variant_id: variant.id.clone(),
                        case_id: case.id.clone(),
                        state: case.state.clone(),
                        question: variant.question.clone(),
                        options: self.options.clone(),
                        digest,
                    });
                }
            }
        }

        Ok(ValidatedSuite {
            suite: self.clone(),
            models,
            cells,
            logical_bytes,
            labeled_cases,
            unlabeled_cases,
        })
    }
}

impl CellRequest {
    /// Build a validated `CellRequest` for direct `kj decide ask` flags using
    /// the reserved `$direct` synthetic variant and case IDs.
    pub fn from_direct_flags(
        model: &str,
        state: &str,
        question: &str,
        raw_options: &[String],
    ) -> Result<(Self, ModelSpec, usize), String> {
        let mut total_bytes = model
            .len()
            .saturating_add(state.len())
            .saturating_add(question.len());
        for opt in raw_options {
            total_bytes = total_bytes.saturating_add(opt.len());
        }
        if total_bytes > MAX_INPUT_BYTES {
            return Err(format!(
                "direct ask input is {total_bytes} bytes, over the {MAX_INPUT_BYTES}-byte (64 KiB) limit; nothing was run"
            ));
        }
        let spec = parse_model(model)?;
        validate_text(state, "state")?;
        validate_text(question, "question")?;
        let options = parse_cli_options(raw_options)?;
        validate_options_map(&options, question)?;
        let payload = canonical_logical_payload(&spec.model, state, question, &options)?;
        let digest = crate::council::programs::sha256_of(payload.as_bytes());
        let cell = Self {
            version: DECIDE_VERSION,
            model: spec.model.clone(),
            variant_id: RESERVED_DIRECT_ID.to_string(),
            case_id: RESERVED_DIRECT_ID.to_string(),
            state: state.to_string(),
            question: question.to_string(),
            options,
            digest,
        };
        Ok((cell, spec, payload.len()))
    }

    /// Validate a parsed `CellRequest` and recompute its logical digest.
    pub fn validate(&self) -> Result<(ModelSpec, usize), String> {
        if self.version != DECIDE_VERSION {
            return Err(format!(
                "unsupported cell version {}; expected {DECIDE_VERSION}",
                self.version
            ));
        }
        let spec = parse_model(&self.model)?;
        validate_id(&self.variant_id, "variant_id", true)?;
        validate_id(&self.case_id, "case_id", true)?;
        validate_text(&self.state, "state")?;
        validate_text(&self.question, "question")?;
        validate_options_map(&self.options, &self.question)?;
        let payload = canonical_logical_payload(&self.model, &self.state, &self.question, &self.options)?;
        let expected_digest = crate::council::programs::sha256_of(payload.as_bytes());
        if self.digest != expected_digest {
            return Err(format!(
                "cell digest mismatch: got {:?}, expected {expected_digest:?}; state, question, options, or model changed",
                self.digest
            ));
        }
        Ok((spec, payload.len()))
    }
}

/// Enforce the independent 64 KiB cap on both human text and serialized JSON data.
pub fn check_output_cap(message: &str, data: &serde_json::Value) -> Result<(), String> {
    if message.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "output text is {} bytes, over the {MAX_OUTPUT_BYTES}-byte (64 KiB) output limit; \
             narrow the input or select a single cell with `--cell '<N>'`",
            message.len()
        ));
    }
    let json = serde_json::to_string(data)
        .map_err(|e| format!("could not serialize output JSON: {e}"))?;
    if json.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "serialized result is {} bytes, over the {MAX_OUTPUT_BYTES}-byte (64 KiB) output limit; \
             narrow the input or select a single cell with `--cell '<N>'`",
            json.len()
        ));
    }
    Ok(())
}
