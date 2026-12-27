//! Hosted Decisions API client (`gate` slot only; no chat turns).
//!
//! Speaks OpenRouter (`state`), Gemini (`input`), and OpenAI (`input`, array
//! `questions`) endpoints. Yes/no, `choice`, and `score` questions go to all
//! three; [`Wire`] differences live in the request serializer and the reply
//! parser. Each API's documented limits are refused before sending, and a reply
//! that does not match its questions is an error.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::llm::endpoint::Endpoint;
use crate::llm::session::Origin;
use crate::llm::{LlmError, LlmResult, http_user_agent};

/// OpenRouter's Decisions endpoint.
pub const OPENROUTER_DECISIONS_URL: &str = "https://openrouter.ai/api/alpha/decisions";

/// OpenRouter's Decisions endpoint outside its alpha path.
const OPENROUTER_V1_DECISIONS_URL: &str = "https://openrouter.ai/api/v1/decisions";

/// Google's Gemini Decisions endpoint.
pub const GEMINI_DECISIONS_URL: &str = "https://generativelanguage.googleapis.com/v1beta/decisions";

/// OpenAI's Decisions endpoint.
pub const OPENAI_DECISIONS_URL: &str = "https://api.openai.com/v1/decisions";

/// The largest reply body read; a longer one is unreadable.
pub const MAX_REPLY_BYTES: usize = 1 << 20;

/// The least slack a sum of probabilities is given ([`sum_tolerance`]).
pub const PROBABILITY_SUM_TOLERANCE: f64 = 1e-3;

/// How far `n` probabilities may sum from 1. Providers report them rounded to
/// two decimals, so each may be off by 0.005; the slack stops at 0.02.
fn sum_tolerance(n: usize) -> f64 {
    (0.005 * n as f64).clamp(PROBABILITY_SUM_TOLERANCE, 0.02) + 1e-9
}

/// Read a decisions endpoint: its wire, from the end of its path
/// (`/api/alpha/decisions` is OpenRouter, `/v1beta/decisions` is Gemini,
/// `/v1/decisions` is OpenAI, except openrouter.ai's own
/// `/api/v1/decisions`), and the URL as it is stored and sent, trimmed
/// and without a trailing slash. The endpoint is https, or http on a
/// loopback host, and carries no user info, query, or fragment, where a key
/// would sit in config; that refusal does not echo the URL. Any other URL is
/// refused, naming the APIs' endpoints. See [`endpoint_with_plain_http`] for
/// a keyless gateway.
pub fn endpoint(url: &str) -> Result<(Wire, String), String> {
    endpoint_with_plain_http(url, false)
}

/// [`endpoint`], and with `allow_plain_http` also plain http to a remote
/// host. Only a backend that sends no key may allow it (a Tailscale gateway
/// that authenticates by network identity); a key never crosses cleartext.
pub fn endpoint_with_plain_http(url: &str, allow_plain_http: bool) -> Result<(Wire, String), String> {
    let refuse = |why: String| {
        format!(
            "{why}; a decisions backend's --base-url is the full endpoint, {OPENROUTER_DECISIONS_URL}, \
             {GEMINI_DECISIONS_URL}, or {OPENAI_DECISIONS_URL} (another https host with the same path works too)"
        )
    };
    let url = url.trim();
    if url.is_empty() {
        return Err(refuse("it has no --base-url".into()));
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| refuse(format!("{url} is not a URL ({e})")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("a decisions --base-url must not carry user info, a query, or a fragment, which would keep a key \
                    in config; name the key with --api-key-file or --api-key-env"
            .into());
    }
    let loopback = match parsed.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    let host = match (parsed.scheme(), parsed.host_str()) {
        ("https", Some(host)) => host,
        ("http", Some(host)) if loopback || allow_plain_http => host,
        (scheme, _) => {
            return Err(refuse(format!(
                "{url} uses {scheme}; a decisions endpoint is https, or http on a loopback host \
                 (plain http to another host needs --key-optional with no --api-key-env or --api-key-file)"
            )));
        }
    };
    let path = parsed.path().trim_end_matches('/');
    let openrouter_v1 = host == "openrouter.ai" && path == "/api/v1/decisions";
    let wire = if path.ends_with("/api/alpha/decisions") || openrouter_v1 {
        Wire::OpenRouter
    } else if path.ends_with("/v1beta/decisions") {
        Wire::Gemini
    } else if path.ends_with("/v1/decisions") {
        Wire::OpenAi
    } else {
        return Err(refuse(format!("{url} is not a Decisions endpoint")));
    };
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok((wire, format!("{}://{host}{port}{path}", parsed.scheme())))
}

/// A `choice` may name at most this many options.
pub const MAX_CHOICE_OPTIONS: usize = 255;

/// A `score` may have at most this many levels on Gemini, and on an OpenRouter
/// model whose maker documents no smaller limit.
pub const MAX_SCORE_LEVELS: usize = 255;

/// The most levels OpenAI and TypeSafe's Jev document for a `score`.
pub const MAX_SHORT_SCORE_LEVELS: usize = 10;

/// The most questions OpenAI takes in one request.
pub const MAX_OPENAI_QUESTIONS: usize = 400;

/// The most questions Gemini takes in one request.
pub const MAX_GEMINI_QUESTIONS: usize = 1000;

/// Gemini's rule for a question key: 1 to 64 of `[A-Za-z0-9_-]`.
fn gemini_question_key(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Gemini's rule for an option key: 1 to 128 characters and at most 512 bytes;
/// ASCII spaces only inside it, no control characters, no other spaces.
fn gemini_option_key(label: &str) -> bool {
    (1..=128).contains(&label.chars().count())
        && label.len() <= 512
        && !label.starts_with(' ')
        && !label.ends_with(' ')
        && !label.chars().any(|c| c.is_control() || (c != ' ' && c.is_whitespace()))
}

/// Which Decisions API a backend speaks. The field names, the key header and
/// the reply differ; the question types are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// Bearer key, the state under `state`.
    OpenRouter,
    /// `x-goog-api-key`, the state under `input` as text.
    Gemini,
    /// Bearer key, the state under `input` as text, and `questions`,
    /// `answers`, and `probabilities` as arrays.
    OpenAi,
}

impl Wire {
    /// The wire a decisions endpoint speaks ([`endpoint`]).
    pub fn for_url(url: &str) -> Result<Self, String> {
        endpoint(url).map(|(wire, _)| wire)
    }

    /// [`Self::for_url`] for a backend that may allow plain http
    /// ([`endpoint_with_plain_http`]).
    pub fn for_url_with_plain_http(url: &str, allow_plain_http: bool) -> Result<Self, String> {
        endpoint_with_plain_http(url, allow_plain_http).map(|(wire, _)| wire)
    }

    /// The API's name, for `kj backend show`.
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenRouter => "OpenRouter Decisions API",
            Self::Gemini => "Gemini Decisions API",
            Self::OpenAi => "OpenAI Decisions API",
        }
    }

    /// The environment variable a backend of this wire reads its key from
    /// when it names no key source.
    pub fn standard_env_var(self) -> &'static str {
        match self {
            Self::OpenRouter => "OPENROUTER_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
        }
    }

    /// The standard key variable for `url`, read only when it is the API's
    /// own endpoint: [`OPENROUTER_DECISIONS_URL`], [`GEMINI_DECISIONS_URL`], or
    /// [`OPENAI_DECISIONS_URL`].
    /// Any other host, a proxy included, names its own key source, so one
    /// provider's key never goes to another host.
    pub fn hosted_key_env(url: &str) -> Option<&'static str> {
        match endpoint(url).ok()?.1.as_str() {
            OPENROUTER_DECISIONS_URL | OPENROUTER_V1_DECISIONS_URL => Some(Self::OpenRouter.standard_env_var()),
            GEMINI_DECISIONS_URL => Some(Self::Gemini.standard_env_var()),
            OPENAI_DECISIONS_URL => Some(Self::OpenAi.standard_env_var()),
            _ => None,
        }
    }

    /// The models this wire is known to serve.
    pub fn models(self) -> Vec<&'static str> {
        match self {
            Self::OpenRouter => vec!["typesafe/jev-1.14", "typesafe/jev-1.13", "~typesafe/jev-latest"],
            Self::Gemini => vec!["gemini-decision-2", "gemini-decision-1"],
            Self::OpenAi => vec!["gpt-6-luna"],
        }
    }
}

/// One `choice` question: pick one label among the options.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// The question, as the model reads it.
    pub instructions: String,
    /// Each option's label and what it means; 2 to 255 of them.
    pub options: BTreeMap<String, String>,
    /// Auxiliary question: a missing or malformed answer is omitted from
    /// [`DecisionResponse::answers`] instead of failing the whole reply.
    pub optional: bool,
    /// The first label [`Choice::new`] was given twice, which
    /// [`Self::validate`] refuses.
    repeated: Option<String>,
}

impl Choice {
    /// A question from its instructions and `(label, meaning)` pairs.
    pub fn new<K: Into<String>, V: Into<String>>(
        instructions: impl Into<String>,
        options: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let mut map = BTreeMap::new();
        let mut repeated = None;
        for (label, meaning) in options {
            let label = label.into();
            if map.insert(label.clone(), meaning.into()).is_some() && repeated.is_none() {
                repeated = Some(label);
            }
        }
        Self { instructions: instructions.into(), options: map, optional: false, repeated }
    }

    /// Marks this question auxiliary: [`DecisionResponse::parse`] drops an
    /// absent or invalid answer for it without failing required questions.
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    /// Refuses what the providers accept but answer wrongly: no instructions,
    /// fewer than 2 or more than [`MAX_CHOICE_OPTIONS`] options, an empty
    /// label, a label given twice.
    pub(crate) fn validate(&self, id: &str) -> Result<(), DecideError> {
        let bad = |why: String| DecideError::InvalidQuestion { id: id.to_string(), why };
        if let Some(label) = &self.repeated {
            return Err(bad(format!("option label {label:?} is given twice")));
        }
        if self.instructions.trim().is_empty() {
            return Err(bad("its instructions are empty; say what to decide".into()));
        }
        let n = self.options.len();
        if !(2..=MAX_CHOICE_OPTIONS).contains(&n) {
            return Err(bad(format!(
                "a choice needs 2 to {MAX_CHOICE_OPTIONS} options, got {n}; with one option the answer is always 1.0"
            )));
        }
        if let Some(label) = self.options.keys().find(|l| l.trim().is_empty()) {
            return Err(bad(format!("option label {label:?} is empty")));
        }
        Ok(())
    }
}

/// One yes/no question: the probability from 0 to 1 that the answer is yes.
/// Gemini and OpenRouter call it `noul` and take the criteria as fields.
/// OpenAI calls it `predicate` and has no such field, so each criterion follows
/// the instructions there on its own line, `Yes means: ...` and
/// `No means: ...`. One question set runs unchanged on every [`Wire`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Noul {
    /// The question, as the model reads it.
    pub instructions: String,
    /// Optional description of what a `true` (yes) answer means.
    pub true_criteria: Option<String>,
    /// Optional description of what a `false` (no) answer means.
    pub false_criteria: Option<String>,
    /// Auxiliary question: a missing or malformed answer is omitted instead of
    /// failing the whole reply.
    pub optional: bool,
}

impl Noul {
    /// A yes/no question with instructions.
    pub fn new(instructions: impl Into<String>) -> Self {
        Self {
            instructions: instructions.into(),
            true_criteria: None,
            false_criteria: None,
            optional: false,
        }
    }

    /// Sets optional descriptions for `true` and `false` outcomes.
    pub fn with_criteria(mut self, true_criteria: impl Into<String>, false_criteria: impl Into<String>) -> Self {
        self.true_criteria = Some(true_criteria.into());
        self.false_criteria = Some(false_criteria.into());
        self
    }

    /// Marks this question auxiliary.
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    /// Refuses empty instructions or empty criterion descriptions when set.
    pub fn validate(&self, id: &str) -> Result<(), DecideError> {
        let bad = |why: String| DecideError::InvalidQuestion { id: id.to_string(), why };
        if self.instructions.trim().is_empty() {
            return Err(bad("its instructions are empty; say what to decide".into()));
        }
        if let Some(t) = &self.true_criteria
            && t.trim().is_empty()
        {
            return Err(bad("true criterion description is empty".into()));
        }
        if let Some(f) = &self.false_criteria
            && f.trim().is_empty()
        {
            return Err(bad("false criterion description is empty".into()));
        }
        Ok(())
    }

}

/// One `score` (ordered rubric) question: 2 or more ordered levels, up to the
/// API's limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Score {
    /// The question, as the model reads it.
    pub instructions: String,
    /// Ordered level descriptions from lowest to highest.
    pub levels: Vec<String>,
    /// Auxiliary question: a missing or malformed answer is omitted instead of
    /// failing the whole reply.
    pub optional: bool,
}

impl Score {
    /// A rubric question from its instructions and ordered level descriptions.
    pub fn new<V: Into<String>>(instructions: impl Into<String>, levels: impl IntoIterator<Item = V>) -> Self {
        Self {
            instructions: instructions.into(),
            levels: levels.into_iter().map(Into::into).collect(),
            optional: false,
        }
    }

    /// Marks this question auxiliary.
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    /// Refuses empty instructions, fewer than 2 or more than
    /// [`MAX_SCORE_LEVELS`] levels, or any empty level description.
    /// [`DecisionRequest::new`] holds an API to its smaller limit.
    pub fn validate(&self, id: &str) -> Result<(), DecideError> {
        let bad = |why: String| DecideError::InvalidQuestion { id: id.to_string(), why };
        if self.instructions.trim().is_empty() {
            return Err(bad("its instructions are empty; say what to decide".into()));
        }
        let n = self.levels.len();
        if !(2..=MAX_SCORE_LEVELS).contains(&n) {
            return Err(bad(format!("a score needs 2 to {MAX_SCORE_LEVELS} levels, got {n}")));
        }
        if let Some((idx, _)) = self.levels.iter().enumerate().find(|(_, l)| l.trim().is_empty()) {
            return Err(bad(format!("level {idx} description is empty")));
        }
        Ok(())
    }

}

/// One yes/no answer, checked for probability bounds.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct NoulAnswer {
    /// Probability from 0 to 1 that the answer is yes/true.
    pub noul: f64,
    /// The provider's confidence, when it reports one.
    #[serde(default)]
    pub confidence: Option<f64>,
}

impl NoulAnswer {
    /// Reads one answer object in `wire`'s shape: OpenAI names the value
    /// `probability` and gives no confidence.
    fn read(wire: Wire, value: &serde_json::Value, id: &str) -> Result<Self, DecideError> {
        if wire != Wire::OpenAi {
            return Self::parse_and_check(value, id);
        }
        let Some(p) = value.get("probability") else {
            return Err(DecideError::Mismatch { id: id.to_string(), why: "the predicate answer has no probability".into() });
        };
        Self::parse_and_check(&serde_json::json!({"noul": p}), id)
    }

    /// Reads and validates a `noul` answer JSON object.
    pub fn parse_and_check(value: &serde_json::Value, id: &str) -> Result<Self, DecideError> {
        let mismatch = |why: String| DecideError::Mismatch { id: id.to_string(), why };
        let ans: Self = serde_json::from_value(value.clone())
            .map_err(|e| mismatch(format!("unreadable noul answer: {e}")))?;
        if !ans.noul.is_finite() || !(0.0..=1.0).contains(&ans.noul) {
            return Err(mismatch(format!("noul probability {} is outside 0..=1", ans.noul)));
        }
        if let Some(c) = ans.confidence
            && (!c.is_finite() || !(0.0..=1.0).contains(&c))
        {
            return Err(mismatch(format!("confidence {c} is outside 0..=1")));
        }
        Ok(ans)
    }
}

/// One `score` answer, checked against its rubric's probabilities.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ScoreAnswer {
    /// Expected weighted score across the rubric levels.
    pub score: f64,
    /// Probability for each level label.
    pub probabilities: BTreeMap<String, f64>,
    /// Optional provider legend mapping level label to description.
    #[serde(default)]
    pub legend: BTreeMap<String, String>,
    /// The provider's confidence, when it reports one.
    #[serde(default)]
    pub confidence: Option<f64>,
}

impl ScoreAnswer {
    /// Reads one answer object in `wire`'s shape. OpenAI lists
    /// `{value, label, probability}` per level and gives no legend. A level is
    /// matched by `value`, its index; the echoed label is not read, and the
    /// legend is the levels as sent.
    fn read(wire: Wire, value: &serde_json::Value, id: &str, question: &Score) -> Result<Self, DecideError> {
        if wire != Wire::OpenAi {
            return Self::parse_and_check(value, id, question);
        }
        #[derive(Deserialize)]
        struct Level {
            value: usize,
            probability: f64,
        }
        #[derive(Deserialize)]
        struct Raw {
            score: f64,
            probabilities: Vec<Level>,
            #[serde(default)]
            confidence: Option<f64>,
        }
        let mismatch = |why: String| DecideError::Mismatch { id: id.to_string(), why };
        let raw: Raw = serde_json::from_value(value.clone())
            .map_err(|e| mismatch(format!("unreadable score answer: {e}")))?;
        let (mut probabilities, mut legend) = (BTreeMap::new(), BTreeMap::new());
        for level in raw.probabilities {
            let Some(sent) = question.levels.get(level.value) else {
                return Err(mismatch(format!("level {} was not asked", level.value)));
            };
            if probabilities.insert(level.value.to_string(), level.probability).is_some() {
                return Err(mismatch(format!("the reply gives level {} a probability twice", level.value)));
            }
            legend.insert(level.value.to_string(), sent.clone());
        }
        Self { score: raw.score, probabilities, legend, confidence: raw.confidence }.checked(id, question)
    }

    /// Reads and validates a `score` answer JSON object.
    pub fn parse_and_check(value: &serde_json::Value, id: &str, question: &Score) -> Result<Self, DecideError> {
        let mismatch = |why: String| DecideError::Mismatch { id: id.to_string(), why };
        let ans: Self = serde_json::from_value(value.clone())
            .map_err(|e| mismatch(format!("unreadable score answer: {e}")))?;
        ans.checked(id, question)
    }

    /// Checks the answer against its question: a probability from 0 to 1 for
    /// each level index and no other, summing to 1 within [`sum_tolerance`];
    /// a score on the scale; and a confidence, when given, from 0 to 1.
    fn checked(self, id: &str, question: &Score) -> Result<Self, DecideError> {
        let mismatch = |why: String| DecideError::Mismatch { id: id.to_string(), why };
        let n = question.levels.len();
        let top = (n - 1) as f64;
        if !(0.0..=top).contains(&self.score) {
            return Err(mismatch(format!("score {} is outside 0 to {top}", self.score)));
        }
        if self.probabilities.len() != n {
            return Err(mismatch(format!("expected {n} level probabilities, got {}", self.probabilities.len())));
        }
        if let Some(level) = (0..n).find(|i| !self.probabilities.contains_key(&i.to_string())) {
            return Err(mismatch(format!("level {level} has no probability")));
        }
        if let Some((label, p)) = self.probabilities.iter().find(|(_, p)| !(0.0..=1.0).contains(*p)) {
            return Err(mismatch(format!("probability for level {label:?} is {p}, outside 0..=1")));
        }
        let sum: f64 = self.probabilities.values().sum();
        if (sum - 1.0).abs() > sum_tolerance(n) {
            return Err(mismatch(format!("probabilities sum to {sum}, expected 1.0")));
        }
        if let Some(c) = self.confidence
            && !(0.0..=1.0).contains(&c)
        {
            return Err(mismatch(format!("confidence {c} is outside 0..=1")));
        }
        Ok(self)
    }
}

/// Media resolution hint for Gemini Decisions image and video content blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaResolution {
    Low,
    Medium,
    High,
}

impl MediaResolution {
    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Source payload for a multimodal content block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    /// Base64-encoded inline bytes and their MIME type (never generic binary).
    Inline { data: String, mime_type: String },
    /// Public or signed HTTPS URL, or Files API URI, and its MIME type. The
    /// Decisions API takes no `gs://` URI.
    Uri { uri: String, mime_type: String },
}

impl MediaSource {
    fn validate(&self, id: &str) -> Result<(), DecideError> {
        let bad = |why: String| DecideError::InvalidQuestion { id: id.to_string(), why };
        match self {
            Self::Inline { data, mime_type } => {
                if data.trim().is_empty() {
                    return Err(bad("inline media data is empty".into()));
                }
                if mime_type.trim().is_empty() {
                    return Err(bad("inline media mime_type is empty".into()));
                }
            }
            Self::Uri { uri, mime_type } => {
                if uri.trim().is_empty() {
                    return Err(bad("media uri is empty".into()));
                }
                if mime_type.trim().is_empty() {
                    return Err(bad("media mime_type is empty".into()));
                }
            }
        }
        Ok(())
    }

    fn insert_into(&self, map: &mut serde_json::Map<String, serde_json::Value>) {
        match self {
            Self::Inline { data, mime_type } => {
                map.insert("data".into(), serde_json::Value::String(data.clone()));
                map.insert("mime_type".into(), serde_json::Value::String(mime_type.clone()));
            }
            Self::Uri { uri, mime_type } => {
                map.insert("uri".into(), serde_json::Value::String(uri.clone()));
                map.insert("mime_type".into(), serde_json::Value::String(mime_type.clone()));
            }
        }
    }
}

/// One content block for Gemini Decisions multimodal `input`.
///
/// Mirrors the Gemini Interactions API content block schema (`text`, `image`,
/// `audio`, `video`, `document`). Tool-call, tool-result, and thought blocks
/// are not supported by the Decisions endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentBlock {
    Text { text: String },
    Image { source: MediaSource, resolution: Option<MediaResolution> },
    Audio { source: MediaSource },
    Video { source: MediaSource, resolution: Option<MediaResolution> },
    Document { source: MediaSource },
}

impl ContentBlock {
    /// Builds a Gemini Decisions media block from a CAS object's hash, MIME
    /// type, and optional base64 bytes, reusing [`crate::llm::gemini_wire_type`]
    /// and [`crate::llm::media_or_marker`]. Unsupported MIME types, unrecorded
    /// types, or missing bytes fall back to a [`ContentBlock::Text`] marker.
    pub fn from_cas_media(
        hash: &str,
        media_type: &str,
        data_base64: Option<&str>,
        resolution: Option<MediaResolution>,
    ) -> Self {
        match crate::llm::media_or_marker(
            hash,
            media_type,
            data_base64,
            |t| crate::llm::gemini_wire_type(t).is_some() || t.eq_ignore_ascii_case("application/pdf"),
            "PNG/JPEG/WebP/HEIC/HEIF images, WAV/MP3/M4A/AIFF/AAC/OGG/FLAC/WebM/Opus audio, video, and PDF documents",
        ) {
            Ok(data) => {
                let wire_type = crate::llm::gemini_wire_type(media_type).unwrap_or(media_type);
                let source = MediaSource::Inline { data: data.to_string(), mime_type: wire_type.to_string() };
                if wire_type.to_ascii_lowercase().starts_with("image/") {
                    Self::Image { source, resolution }
                } else if wire_type.to_ascii_lowercase().starts_with("audio/") {
                    Self::Audio { source }
                } else if wire_type.to_ascii_lowercase().starts_with("video/") {
                    Self::Video { source, resolution }
                } else {
                    Self::Document { source }
                }
            }
            Err(marker) => Self::Text { text: marker },
        }
    }

    /// Serializes this block in Gemini's Decisions API `input` array shape.
    pub fn to_gemini_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        match self {
            Self::Text { text } => {
                map.insert("type".into(), serde_json::Value::String("text".into()));
                map.insert("text".into(), serde_json::Value::String(text.clone()));
            }
            Self::Image { source, resolution } => {
                map.insert("type".into(), serde_json::Value::String("image".into()));
                source.insert_into(&mut map);
                if let Some(res) = resolution {
                    map.insert("resolution".into(), serde_json::Value::String(res.as_str().into()));
                }
            }
            Self::Audio { source } => {
                map.insert("type".into(), serde_json::Value::String("audio".into()));
                source.insert_into(&mut map);
            }
            Self::Video { source, resolution } => {
                map.insert("type".into(), serde_json::Value::String("video".into()));
                source.insert_into(&mut map);
                if let Some(res) = resolution {
                    map.insert("resolution".into(), serde_json::Value::String(res.as_str().into()));
                }
            }
            Self::Document { source } => {
                map.insert("type".into(), serde_json::Value::String("document".into()));
                source.insert_into(&mut map);
            }
        }
        serde_json::Value::Object(map)
    }
}

/// A single typed question sent in a [`DecisionRequest`].
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    Choice(Choice),
    Noul(Noul),
    Score(Score),
}

impl From<Choice> for Question {
    fn from(q: Choice) -> Self {
        Self::Choice(q)
    }
}

impl From<Noul> for Question {
    fn from(q: Noul) -> Self {
        Self::Noul(q)
    }
}

impl From<Score> for Question {
    fn from(q: Score) -> Self {
        Self::Score(q)
    }
}

impl Question {
    /// Whether this question is auxiliary (absent/invalid answers are omitted).
    pub fn is_optional(&self) -> bool {
        match self {
            Self::Choice(q) => q.optional,
            Self::Noul(q) => q.optional,
            Self::Score(q) => q.optional,
        }
    }

    /// Validates this question for `wire`: what every API refuses, then
    /// this API's own limits.
    pub fn validate(&self, id: &str, wire: Wire) -> Result<(), DecideError> {
        let bad = |why: String| DecideError::InvalidQuestion { id: id.to_string(), why };
        match self {
            Self::Choice(q) => q.validate(id)?,
            Self::Noul(q) => q.validate(id)?,
            Self::Score(q) => q.validate(id)?,
        }
        match (wire, self) {
            (Wire::OpenAi, Self::Score(q)) if q.levels.len() > MAX_SHORT_SCORE_LEVELS => Err(bad(format!(
                "the {} takes 2 to {MAX_SHORT_SCORE_LEVELS} score levels, got {}",
                wire.label(),
                q.levels.len()
            ))),
            (Wire::Gemini, _) if !gemini_question_key(id) => Err(bad(format!(
                "the {} takes a question key of 1 to 64 characters matching [A-Za-z0-9_-]",
                wire.label()
            ))),
            (Wire::Gemini, Self::Choice(q)) => match q.options.keys().find(|l| !gemini_option_key(l)) {
                Some(label) => Err(bad(format!(
                    "option key {label:?} breaks the {}'s rule: 1 to 128 characters, at most 512 bytes, no leading \
                     or trailing space, no control character, no space but ASCII",
                    wire.label()
                ))),
                None => Ok(()),
            },
            _ => Ok(()),
        }
    }

    /// The `questions` map entry on OpenRouter and Gemini, which differ in the
    /// names of a yes/no question's criteria.
    fn to_map_json(&self, wire: Wire) -> serde_json::Value {
        match self {
            Self::Choice(q) => serde_json::json!({
                "type": "choice",
                "instructions": q.instructions,
                "criteria": q.options,
            }),
            Self::Noul(q) => {
                let mut entry = serde_json::json!({"type": "noul", "instructions": q.instructions});
                let (yes, no) = match wire {
                    Wire::Gemini => ("true_description", "false_description"),
                    Wire::OpenRouter | Wire::OpenAi => ("true", "false"),
                };
                for (name, meaning) in [(yes, &q.true_criteria), (no, &q.false_criteria)] {
                    if let Some(meaning) = meaning {
                        entry["criteria"][name] = serde_json::Value::String(meaning.clone());
                    }
                }
                entry
            }
            Self::Score(q) => serde_json::json!({
                "type": "score",
                "instructions": q.instructions,
                "criteria": q.levels,
            }),
        }
    }

    /// The `questions` array entry on OpenAI.
    fn to_openai_json(&self, id: &str) -> serde_json::Value {
        match self {
            Self::Choice(q) => {
                let choices: Vec<serde_json::Value> = q
                    .options
                    .iter()
                    .map(|(label, meaning)| serde_json::json!({"value": label, "description": meaning}))
                    .collect();
                serde_json::json!({"type": "choice", "name": id, "instructions": q.instructions, "choices": choices})
            }
            Self::Noul(q) => {
                let mut instructions = q.instructions.clone();
                for (lead, meaning) in [("Yes means", &q.true_criteria), ("No means", &q.false_criteria)] {
                    if let Some(meaning) = meaning {
                        instructions.push_str(&format!("\n{lead}: {meaning}"));
                    }
                }
                serde_json::json!({"type": "predicate", "name": id, "instructions": instructions})
            }
            Self::Score(q) => {
                let levels: Vec<serde_json::Value> =
                    q.levels.iter().map(|label| serde_json::json!({"label": label})).collect();
                serde_json::json!({"type": "score", "name": id, "instructions": q.instructions, "levels": levels})
            }
        }
    }
}

/// Shared input payload for a [`DecisionRequest`].
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Text(String),
    Json(serde_json::Value),
    /// Multimodal content blocks (this client sends them to [`Wire::Gemini`]
    /// only).
    Blocks(Vec<ContentBlock>),
}

impl From<String> for Input {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<&str> for Input {
    fn from(s: &str) -> Self {
        Self::Text(s.to_string())
    }
}

impl From<serde_json::Value> for Input {
    fn from(v: serde_json::Value) -> Self {
        match v {
            serde_json::Value::String(s) => Self::Text(s),
            other => Self::Json(other),
        }
    }
}

impl From<Vec<ContentBlock>> for Input {
    fn from(blocks: Vec<ContentBlock>) -> Self {
        Self::Blocks(blocks)
    }
}

impl Input {
    fn validate(&self, wire: Wire) -> Result<(), DecideError> {
        let Self::Blocks(blocks) = self else { return Ok(()) };
        if wire != Wire::Gemini {
            return Err(DecideError::InvalidQuestion {
                id: "input".into(),
                why: format!("this client sends multimodal input blocks only to Gemini, not the {}", wire.label()),
            });
        }
        if blocks.is_empty() {
            return Err(DecideError::InvalidQuestion {
                id: "input".into(),
                why: "input blocks must not be empty".into(),
            });
        }
        for (idx, block) in blocks.iter().enumerate() {
            let id = format!("input[{idx}]");
            match block {
                ContentBlock::Text { text } if text.trim().is_empty() => {
                    return Err(DecideError::InvalidQuestion {
                        id,
                        why: "text content block is empty".into(),
                    });
                }
                ContentBlock::Text { .. } => {}
                ContentBlock::Image { source, .. }
                | ContentBlock::Audio { source }
                | ContentBlock::Video { source, .. }
                | ContentBlock::Document { source } => source.validate(&id)?,
            }
        }
        Ok(())
    }

    fn as_text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Json(v) => serde_json::to_string_pretty(v).expect("a JSON value serializes"),
            Self::Blocks(_) => unreachable!("Input::Blocks is validated as Gemini-only"),
        }
    }
}

/// One typed answer, checked against its [`Question`].
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The model declined this question. It says nothing about the input, so
    /// it is never a verdict; other questions may still be answered.
    Refused,
    Choice(ChoiceAnswer),
    Noul(NoulAnswer),
    Score(ScoreAnswer),
}

impl Answer {
    pub fn as_choice(&self) -> Option<&ChoiceAnswer> {
        match self {
            Self::Choice(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_noul(&self) -> Option<&NoulAnswer> {
        match self {
            Self::Noul(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_score(&self) -> Option<&ScoreAnswer> {
        match self {
            Self::Score(a) => Some(a),
            _ => None,
        }
    }

    pub fn confidence(&self) -> Option<f64> {
        match self {
            Self::Refused => None,
            Self::Choice(a) => a.confidence,
            Self::Noul(a) => a.confidence,
            Self::Score(a) => a.confidence,
        }
    }
}

/// A checked request: one model, the input, and the typed questions, on one wire.
#[derive(Debug, Clone)]
pub struct DecisionRequest {
    wire: Wire,
    model: String,
    input: Input,
    questions: BTreeMap<String, Question>,
}

impl DecisionRequest {
    /// Builds a request, refusing an empty question map, invalid input, or any
    /// question unsupported on `wire`.
    pub fn new(
        wire: Wire,
        model: impl Into<String>,
        input: impl Into<Input>,
        questions: BTreeMap<String, Question>,
    ) -> Result<Self, DecideError> {
        let input = input.into();
        input.validate(wire)?;
        if questions.is_empty() {
            return Err(DecideError::NoQuestions);
        }
        let max = match wire {
            Wire::OpenAi => Some(MAX_OPENAI_QUESTIONS),
            Wire::Gemini => Some(MAX_GEMINI_QUESTIONS),
            Wire::OpenRouter => None,
        };
        if let Some(max) = max.filter(|max| questions.len() > *max) {
            return Err(DecideError::TooManyQuestions { api: wire.label(), max, got: questions.len() });
        }
        let model = model.into();
        // OpenRouter documents no level limit; TypeSafe's applies to its models.
        let jev = wire == Wire::OpenRouter && model.trim_start_matches('~').starts_with("typesafe/");
        for (id, q) in &questions {
            q.validate(id, wire)?;
            if let Question::Score(score) = q
                && jev
                && score.levels.len() > MAX_SHORT_SCORE_LEVELS
            {
                return Err(DecideError::InvalidQuestion {
                    id: id.clone(),
                    why: format!(
                        "TypeSafe's Jev takes 2 to {MAX_SHORT_SCORE_LEVELS} score levels, got {}",
                        score.levels.len()
                    ),
                });
            }
        }
        Ok(Self { wire, model, input, questions })
    }

    /// The JSON body for this request's wire.
    pub fn body(&self) -> serde_json::Value {
        if self.wire == Wire::OpenAi {
            let questions: Vec<serde_json::Value> =
                self.questions.iter().map(|(id, q)| q.to_openai_json(id)).collect();
            return serde_json::json!({
                "model": self.model,
                "input": self.input.as_text(),
                "questions": questions,
            });
        }
        let questions: serde_json::Map<String, serde_json::Value> = self
            .questions
            .iter()
            .map(|(id, q)| (id.clone(), q.to_map_json(self.wire)))
            .collect();
        match self.wire {
            Wire::OpenRouter => {
                let state = match &self.input {
                    Input::Text(s) => serde_json::Value::String(s.clone()),
                    Input::Json(v) => v.clone(),
                    Input::Blocks(_) => unreachable!("Input::Blocks is refused on OpenRouter"),
                };
                serde_json::json!({
                    "model": self.model,
                    "state": state,
                    "questions": questions,
                })
            }
            Wire::Gemini => {
                let input = match &self.input {
                    Input::Blocks(blocks) => {
                        serde_json::Value::Array(blocks.iter().map(ContentBlock::to_gemini_json).collect())
                    }
                    other => serde_json::Value::String(other.as_text()),
                };
                serde_json::json!({
                    "model": self.model,
                    "input": input,
                    "questions": questions,
                })
            }
            Wire::OpenAi => unreachable!("an OpenAI body returned above"),
        }
    }
}

/// One `choice` answer, checked against its question.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ChoiceAnswer {
    /// The label the provider picked.
    pub choice: String,
    /// Every option's probability, each from 0 to 1.
    pub probabilities: BTreeMap<String, f64>,
    /// The provider's confidence, when it reports one.
    #[serde(default)]
    pub confidence: Option<f64>,
}

impl ChoiceAnswer {
    /// Reads one answer object in `wire`'s shape: `probabilities` is a map
    /// of label to probability on OpenRouter and Gemini, and a list of
    /// `{value, probability}` on OpenAI, where a repeated `value` is refused.
    fn read(wire: Wire, value: &serde_json::Value) -> Result<Self, String> {
        match wire {
            Wire::OpenRouter | Wire::Gemini => serde_json::from_value(value.clone()).map_err(|e| e.to_string()),
            Wire::OpenAi => {
                #[derive(Deserialize)]
                struct Probability {
                    value: String,
                    probability: f64,
                }
                #[derive(Deserialize)]
                struct Raw {
                    choice: String,
                    probabilities: Vec<Probability>,
                    #[serde(default)]
                    confidence: Option<f64>,
                }
                let raw: Raw = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
                let mut probabilities = BTreeMap::new();
                for p in raw.probabilities {
                    if probabilities.insert(p.value.clone(), p.probability).is_some() {
                        return Err(format!("the reply gives option {:?} a probability twice", p.value));
                    }
                }
                Ok(Self { choice: raw.choice, probabilities, confidence: raw.confidence })
            }
        }
    }

    /// Checks the answer against its question: the label is an option;
    /// every option, and only an option, has a probability from 0 to 1;
    /// they sum to 1 within [`sum_tolerance`]; the label is the
    /// most likely option (a tie may pick either); and a confidence, when
    /// given, is from 0 to 1.
    pub(crate) fn check(&self, id: &str, question: &Choice) -> Result<(), DecideError> {
        let mismatch = |why: String| DecideError::Mismatch { id: id.to_string(), why };
        if !question.options.contains_key(&self.choice) {
            return Err(mismatch(format!("the chosen label {:?} is not one of the options", self.choice)));
        }
        if let Some(label) = question.options.keys().find(|l| !self.probabilities.contains_key(*l)) {
            return Err(mismatch(format!("option {label:?} has no probability")));
        }
        if let Some(label) = self.probabilities.keys().find(|l| !question.options.contains_key(*l)) {
            return Err(mismatch(format!("the reply gives a probability for {label:?}, which is not an option")));
        }
        if let Some((label, p)) = self.probabilities.iter().find(|(_, p)| !(0.0..=1.0).contains(*p)) {
            return Err(mismatch(format!("option {label:?} has probability {p}, outside 0 to 1")));
        }
        let sum: f64 = self.probabilities.values().sum();
        if (sum - 1.0).abs() > sum_tolerance(self.probabilities.len()) {
            return Err(mismatch(format!("the probabilities sum to {sum}, not 1")));
        }
        let (best, top) = self
            .probabilities
            .iter()
            .fold(("", f64::MIN), |best, (label, p)| if *p > best.1 { (label.as_str(), *p) } else { best });
        if self.probabilities[&self.choice] < top {
            return Err(mismatch(format!(
                "the chosen label {:?} is not the most likely option ({best:?} at {top})",
                self.choice
            )));
        }
        if let Some(c) = self.confidence
            && !(0.0..=1.0).contains(&c)
        {
            return Err(mismatch(format!("the confidence {c} is outside 0 to 1")));
        }
        Ok(())
    }

    /// The probability of `option`, or `None` for a label that was not an
    /// option. A checked answer has one for every option asked.
    pub fn p(&self, option: &str) -> Option<f64> {
        self.probabilities.get(option).copied()
    }
}

/// Token counts and cost as the provider reports them. Gemini spells the
/// counts `total_input_tokens` and `total_output_tokens` and reports no cost;
/// the plain name wins when a reply carries both.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(from = "RawUsage")]
pub struct DecisionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The part of `input_tokens` read from the provider's prompt cache, when
    /// it reports one.
    pub cached_tokens: Option<u64>,
    /// The part of `input_tokens` written to the cache (OpenAI).
    pub cache_write_tokens: Option<u64>,
    /// USD, when the provider reports it.
    pub cost: Option<f64>,
}

#[derive(Deserialize)]
struct RawUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    total_input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    total_output_tokens: Option<u64>,
    /// OpenAI and OpenRouter.
    #[serde(default)]
    input_tokens_details: Option<RawInputDetails>,
    /// Gemini.
    #[serde(default)]
    total_cached_tokens: Option<u64>,
    #[serde(default)]
    cost: Option<f64>,
}

#[derive(Deserialize)]
struct RawInputDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

impl From<RawUsage> for DecisionUsage {
    fn from(r: RawUsage) -> Self {
        let details = r.input_tokens_details.as_ref();
        Self {
            cached_tokens: details.and_then(|d| d.cached_tokens).or(r.total_cached_tokens),
            cache_write_tokens: details.and_then(|d| d.cache_write_tokens),
            input_tokens: r.input_tokens.or(r.total_input_tokens).unwrap_or(0),
            output_tokens: r.output_tokens.or(r.total_output_tokens).unwrap_or(0),
            cost: r.cost,
        }
    }
}

/// The usage a reply body reports, apart from whether the rest of it can be
/// read. `None` when it gives no input count, which is unknown and not zero.
fn reported_usage(body: &str) -> Option<DecisionUsage> {
    #[derive(Deserialize)]
    struct Reply {
        usage: RawUsage,
    }
    let usage = serde_json::from_str::<Reply>(body).ok()?.usage;
    (usage.input_tokens.is_some() || usage.total_input_tokens.is_some()).then(|| usage.into())
}

/// What a decisions call produced: the checked answers or the failure, and
/// the reply body when one arrived.
#[derive(Debug)]
pub struct Decided {
    pub raw: Option<String>,
    /// Whether the provider accepted the request and replied, usable or not.
    pub answered: bool,
    /// The usage the reply reported, read whether or not its answers were
    /// usable. `None` when it reported none.
    pub usage: Option<DecisionUsage>,
    /// The model that answered, read whether or not its answers were usable.
    pub served_model: Option<String>,
    pub result: Result<DecisionResponse, DecideError>,
}

/// The provider's reply, checked against the request that produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResponse {
    /// The versioned model that answered, such as
    /// `typesafe/jev-1.13-20260917`. Gemini names none, so it is the model
    /// asked for.
    pub model: String,
    pub answers: BTreeMap<String, Answer>,
    pub usage: DecisionUsage,
    /// The provider's request id, when it reports one.
    pub id: Option<String>,
}

impl DecisionResponse {
    /// Reads a reply body and checks every answer against `req`.
    pub fn parse(body: &str, req: &DecisionRequest) -> Result<Self, DecideError> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            answers: serde_json::Value,
            #[serde(default)]
            prompt_feedback: serde_json::Value,
            #[serde(default)]
            usage: DecisionUsage,
            #[serde(default)]
            id: Option<String>,
        }
        let raw: Raw = serde_json::from_str(body).map_err(|e| DecideError::Unreadable(e.to_string()))?;
        if req.wire == Wire::Gemini
            && let Some(code) = raw.prompt_feedback["block_reason"].as_str()
        {
            let message = raw.prompt_feedback["block_reason_message"].as_str().unwrap_or_default();
            return Err(DecideError::Blocked { code: code.to_string(), message: message.to_string() });
        }
        if raw.answers.is_null() {
            return Err(DecideError::Unreadable("the reply has no answers".into()));
        }
        let mismatch = |id: &str, why: String| DecideError::Mismatch { id: id.to_string(), why };
        // OpenRouter and Gemini key `answers` by question id; OpenAI lists
        // them, each carrying its `name`. Each wire reads only its own shape.
        let raw_answers: BTreeMap<String, serde_json::Value> = match req.wire {
            Wire::OpenAi => {
                let items = raw
                    .answers
                    .as_array()
                    .ok_or_else(|| DecideError::Unreadable("the reply's answers are not an array".into()))?;
                let mut by_name = BTreeMap::new();
                for item in items {
                    let name = item.get("name").and_then(|n| n.as_str()).ok_or_else(|| {
                        DecideError::Unreadable("an answer in the reply has no string name".into())
                    })?;
                    if by_name.insert(name.to_string(), item.clone()).is_some() {
                        return Err(mismatch(name, "the reply answers it twice".into()));
                    }
                }
                by_name
            }
            Wire::OpenRouter | Wire::Gemini => serde_json::from_value(raw.answers)
                .map_err(|e| DecideError::Unreadable(format!("the reply's answers are not a map by question: {e}")))?,
        };
        if let Some(extra) = raw_answers.keys().find(|k| !req.questions.contains_key(*k)) {
            return Err(mismatch(extra, "the reply answers a question that was not asked".into()));
        }
        let mut answers = BTreeMap::new();
        for (id, question) in &req.questions {
            let optional = question.is_optional();
            let Some(value) = raw_answers.get(id) else {
                if optional {
                    continue;
                }
                return Err(mismatch(id, "the reply has no answer for it".into()));
            };
            let kind = value.get("type").and_then(|t| t.as_str()).unwrap_or("(none)");
            if kind == "refusal" {
                answers.insert(id.clone(), Answer::Refused);
                continue;
            }
            let answer = match question {
                Question::Choice(q) => {
                    if kind != "choice" {
                        if optional {
                            continue;
                        }
                        return Err(mismatch(id, format!("asked for a choice answer, got type {kind}")));
                    }
                    let answer = match ChoiceAnswer::read(req.wire, value) {
                        Ok(a) => a,
                        Err(_) if optional => continue,
                        Err(e) => return Err(mismatch(id, format!("the choice answer could not be read: {e}"))),
                    };
                    if let Err(e) = answer.check(id, q) {
                        if optional {
                            continue;
                        }
                        return Err(e);
                    }
                    Answer::Choice(answer)
                }
                Question::Noul(_) => {
                    let wanted = if req.wire == Wire::OpenAi { "predicate" } else { "noul" };
                    if kind != wanted {
                        if optional {
                            continue;
                        }
                        return Err(mismatch(id, format!("asked for a noul answer, got type {kind}")));
                    }
                    match NoulAnswer::read(req.wire, value, id) {
                        Ok(a) => Answer::Noul(a),
                        Err(_) if optional => continue,
                        Err(e) => return Err(e),
                    }
                }
                Question::Score(q) => {
                    if kind != "score" {
                        if optional {
                            continue;
                        }
                        return Err(mismatch(id, format!("asked for a score answer, got type {kind}")));
                    }
                    match ScoreAnswer::read(req.wire, value, id, q) {
                        Ok(a) => Answer::Score(a),
                        Err(_) if optional => continue,
                        Err(e) => return Err(e),
                    }
                }
            };
            answers.insert(id.clone(), answer);
        }
        Ok(Self {
            model: raw.model.filter(|m| !m.is_empty()).unwrap_or_else(|| req.model.clone()),
            answers,
            usage: raw.usage,
            id: raw.id,
        })
    }
}

/// Why a decision returned no answers.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DecideError {
    #[error("no questions: a decision asks at least one")]
    NoQuestions,
    #[error("too many questions: the {api} takes at most {max} in one request, got {got}")]
    TooManyQuestions { api: &'static str, max: usize, got: usize },
    #[error("question {id:?} is invalid: {why}")]
    InvalidQuestion { id: String, why: String },
    /// The provider refused or failed the request. `message` is its own text.
    #[error("the decisions provider answered HTTP {status}: {message}")]
    Provider { status: u16, message: String },
    /// The model declined to answer. Not a verdict either way.
    #[error("the model refused to answer question {id:?}")]
    Refused { id: String },
    /// The provider's input filter blocked the request, so no question was
    /// evaluated. `code` is its reason, such as `safety`.
    #[error("the decisions provider blocked the input ({code}): {message}")]
    Blocked { code: String, message: String },
    #[error("the provider's reply does not match question {id:?}: {why}")]
    Mismatch { id: String, why: String },
    #[error("the provider's reply could not be read: {0}")]
    Unreadable(String),
    #[error("the decision got no answer in time: {0}")]
    Timeout(String),
    #[error("the decisions request failed before an answer arrived: {0}")]
    Transport(String),
}

impl DecideError {
    /// Whether the same request may pass when sent again: a 408, 409, 425, 429,
    /// or 5xx, a timeout, or a transport failure. Any other failure needs a different
    /// request.
    pub fn retryable(&self) -> bool {
        match self {
            Self::Provider { status, .. } => super::http_status_is_transient(*status),
            Self::Timeout(_) | Self::Transport(_) => true,
            _ => false,
        }
    }
}

/// The provider's `{"error": {"message"}}` text, or the raw body when it has
/// none, so nothing the provider said is dropped.
fn provider_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.to_string())
}

/// The codes Gemini's input filter answers an HTTP 400 with.
const GEMINI_BLOCK_CODES: [&str; 5] = ["safety", "prohibited_content", "blocklist", "image_safety", "content_blocked"];

/// An HTTP 400 body read as an input block, when its code is a safety code.
fn gemini_block(body: &str) -> Option<DecideError> {
    let error = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let code = error["error"]["code"].as_str().filter(|c| GEMINI_BLOCK_CODES.contains(c))?;
    Some(DecideError::Blocked { code: code.to_string(), message: provider_message(body) })
}

/// The error codes OpenAI's and OpenRouter's Decisions endpoints give an
/// HTTP 400 or 403 that rejects the input itself.
const HOSTED_BLOCK_CODES: [&str; 5] = ["cyber_policy", "content_policy_violation", "content_filter", "invalid_prompt", "safety"];

/// An OpenAI or OpenRouter error body read as an input block: a safety code,
/// or the reasons OpenRouter's moderation flagged the input for. Any other
/// error, a bad key or an unknown model among them, is a failed request.
fn hosted_block(status: u16, body: &str) -> Option<DecideError> {
    if !matches!(status, 400 | 403) {
        return None;
    }
    let error = &serde_json::from_str::<serde_json::Value>(body).ok()?["error"];
    let code = error["code"].as_str().filter(|c| HOSTED_BLOCK_CODES.contains(c));
    let flagged = error["metadata"]["reasons"].as_array().is_some_and(|reasons| !reasons.is_empty());
    let code = code.or(flagged.then_some("moderation"))?;
    Some(DecideError::Blocked { code: code.to_string(), message: provider_message(body) })
}

/// A decisions backend's client: one endpoint, one wire, and one key or
/// none (a keyless gateway that authenticates by network identity).
#[derive(Clone)]
pub struct Client {
    name: String,
    wire: Wire,
    url: String,
    key: Option<String>,
    http: reqwest::Client,
    request_timeout: Duration,
    endpoint: Option<Arc<Endpoint>>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("decisions::Client")
            .field("name", &self.name)
            .field("wire", &self.wire)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// `name` is the backend name; `url` is the full endpoint, whose path
    /// picks the wire ([`Wire::for_url`]). No call takes longer than
    /// `request_timeout`. A keyed client refuses plain http to a remote
    /// host, so the key never crosses cleartext.
    pub fn new(name: impl Into<String>, url: &str, key: impl Into<String>, request_timeout: Duration) -> LlmResult<Self> {
        let name = name.into();
        let key = key.into();
        if reqwest::header::HeaderValue::from_str(&key).is_err() {
            return Err(LlmError::AuthError(format!(
                "backend '{name}': the API key is not a valid HTTP header value (it holds a control character, \
                 such as a newline)"
            )));
        }
        Self::build(name, url, Some(key), false, request_timeout)
    }

    /// A client that sends no key, for a gateway that authenticates by
    /// network identity. It allows plain http to a remote host and sends no
    /// `Authorization` or `x-goog-api-key` header.
    pub fn keyless(name: impl Into<String>, url: &str, request_timeout: Duration) -> LlmResult<Self> {
        Self::keyless_with_plain_http(name, url, true, request_timeout)
    }

    /// [`Self::keyless`], with plain http to a remote host allowed only when
    /// `allow_plain_http` is set.
    pub fn keyless_with_plain_http(
        name: impl Into<String>,
        url: &str,
        allow_plain_http: bool,
        request_timeout: Duration,
    ) -> LlmResult<Self> {
        Self::build(name.into(), url, None, allow_plain_http, request_timeout)
    }

    fn build(name: String, url: &str, key: Option<String>, allow_plain_http: bool, request_timeout: Duration) -> LlmResult<Self> {
        let (wire, url) = endpoint_with_plain_http(url, allow_plain_http)
            .map_err(|e| LlmError::InvalidRequest(format!("backend '{name}': {e}")))?;
        // A redirect is never followed: reqwest keeps `x-goog-api-key` on a
        // redirect to another host.
        let http = reqwest::Client::builder()
            .user_agent(http_user_agent())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| LlmError::NetworkError(format!("backend '{name}': could not build an HTTP client: {e}")))?;
        Ok(Self { name, wire, url, key, http, request_timeout, endpoint: None })
    }

    /// Take a slot from `endpoint` before each call.
    pub fn with_endpoint(mut self, endpoint: Arc<Endpoint>) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The endpoint this client takes slots from.
    pub fn endpoint(&self) -> Option<&Arc<Endpoint>> {
        self.endpoint.as_ref()
    }

    /// The backend name.
    pub fn provider_name(&self) -> &str {
        &self.name
    }

    /// The endpoint, normalized ([`endpoint`]).
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn wire(&self) -> Wire {
        self.wire
    }

    /// Asks `questions` about `input` of `model`, and returns the checked
    /// answers. The call, its wait for an endpoint slot included, ends after
    /// `timeout` or the backend's request timeout, whichever is shorter. A
    /// call made for a context names it in the session headers
    /// ([`crate::llm::session`]).
    pub async fn decide(
        &self,
        model: &str,
        input: impl Into<Input>,
        questions: BTreeMap<String, Question>,
        timeout: Duration,
        origin: Option<Origin>,
    ) -> Result<DecisionResponse, DecideError> {
        self.decide_kept(model, input, questions, timeout, origin).await.result
    }

    /// [`Self::decide`], also returning the reply body as the provider sent
    /// it whenever one arrived, whether or not it parsed.
    pub async fn decide_kept(
        &self,
        model: &str,
        input: impl Into<Input>,
        questions: BTreeMap<String, Question>,
        timeout: Duration,
        origin: Option<Origin>,
    ) -> Decided {
        let (mut raw, mut answered) = (None, false);
        let result = self.decide_into(model, input, questions, timeout, origin, &mut raw, &mut answered).await;
        let usage = raw.as_deref().and_then(reported_usage);
        let served_model = match &result {
            Ok(response) => Some(response.model.clone()),
            Err(_) => raw
                .as_deref()
                .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
                .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_string)),
        };
        Decided { raw, answered, usage, served_model, result }
    }

    #[allow(clippy::too_many_arguments)]
    async fn decide_into(
        &self,
        model: &str,
        input: impl Into<Input>,
        questions: BTreeMap<String, Question>,
        timeout: Duration,
        origin: Option<Origin>,
        raw: &mut Option<String>,
        answered: &mut bool,
    ) -> Result<DecisionResponse, DecideError> {
        let req = DecisionRequest::new(self.wire, model, input, questions)?;
        let timeout = timeout.min(self.request_timeout);
        let timed_out = || DecideError::Timeout(format!("backend '{}' gave no answer within {timeout:?}", self.name));
        let deadline = tokio::time::Instant::now() + timeout;
        let slot = crate::llm::endpoint::take_for_request(self.endpoint.as_ref(), timeout)
            .await
            .map_err(|e| DecideError::Timeout(format!("backend '{}' had no free slot: {e}", self.name)))?;
        let post = self.http.post(&self.url);
        let post = match (&self.key, self.wire) {
            (None, _) => post,
            (Some(key), Wire::OpenRouter | Wire::OpenAi) => post.bearer_auth(key),
            (Some(key), Wire::Gemini) => post.header("x-goog-api-key", key),
        };
        let post = crate::llm::session::tag_for(post, origin);
        let call = async {
            let mut resp = post.json(&req.body()).send().await.map_err(|e| DecideError::Transport(e.to_string()))?;
            crate::llm::endpoint::observe(slot.as_ref(), &resp);
            let status = resp.status();
            let mut body = Vec::new();
            let mut truncated = false;
            while let Some(chunk) = resp.chunk().await.map_err(|e| DecideError::Transport(e.to_string()))? {
                if body.len() + chunk.len() > MAX_REPLY_BYTES {
                    body.extend_from_slice(&chunk[..MAX_REPLY_BYTES - body.len()]);
                    truncated = true;
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            let mut text = String::from_utf8_lossy(&body).into_owned();
            if truncated {
                text.push_str(&format!("\n[truncated: the reply is larger than {MAX_REPLY_BYTES} bytes]"));
            }
            Ok::<_, DecideError>((status, text, truncated))
        };
        let (status, body, truncated) = tokio::time::timeout_at(deadline, call).await.map_err(|_| timed_out())??;
        *raw = Some(body.clone());
        *answered = status.is_success();
        if truncated {
            return Err(DecideError::Unreadable(format!("the reply is larger than {MAX_REPLY_BYTES} bytes")));
        }
        let blocked = match self.wire {
            Wire::Gemini => (status.as_u16() == 400).then(|| gemini_block(&body)).flatten(),
            Wire::OpenAi | Wire::OpenRouter => hosted_block(status.as_u16(), &body),
        };
        if let Some(blocked) = blocked {
            return Err(blocked);
        }
        if !status.is_success() {
            return Err(DecideError::Provider { status: status.as_u16(), message: provider_message(&body) });
        }
        DecisionResponse::parse(&body, &req)
    }

    /// [`Self::decide`] for one question under `id`, returning its answer.
    pub async fn choose(
        &self,
        model: &str,
        input: impl Into<Input>,
        id: &str,
        question: &Choice,
        timeout: Duration,
        origin: Option<Origin>,
    ) -> Result<ChoiceAnswer, DecideError> {
        let mut response = self
            .decide(model, input, BTreeMap::from([(id.to_string(), Question::Choice(question.clone()))]), timeout, origin)
            .await?;
        match response.answers.remove(id) {
            Some(Answer::Choice(answer)) => Ok(answer),
            Some(Answer::Refused) => Err(DecideError::Refused { id: id.to_string() }),
            Some(_) => Err(DecideError::Mismatch { id: id.to_string(), why: "expected a choice answer".into() }),
            None => Err(DecideError::Mismatch { id: id.to_string(), why: "the reply has no answer for it".into() }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_council::test_server::{reply, serve};
    use serde_json::json;

    fn verdict() -> Choice {
        Choice::new("which", [("safe", "s"), ("risky", "r"), ("other", "o")])
    }

    fn one(id: &str, q: Choice) -> BTreeMap<String, Question> {
        BTreeMap::from([(id.to_string(), Question::Choice(q))])
    }

    #[test]
    fn the_url_path_picks_the_wire() {
        assert_eq!(Wire::for_url(OPENROUTER_DECISIONS_URL), Ok(Wire::OpenRouter));
        assert_eq!(Wire::for_url(GEMINI_DECISIONS_URL), Ok(Wire::Gemini));
        assert_eq!(Wire::for_url("http://127.0.0.1:9/v1beta/decisions/"), Ok(Wire::Gemini));
        assert_eq!(Wire::for_url("https://proxy.test/or/api/alpha/decisions"), Ok(Wire::OpenRouter));
        for bad in ["https://openrouter.ai/api/v1", "https://generativelanguage.googleapis.com", "not a url"] {
            let err = Wire::for_url(bad).unwrap_err();
            assert!(err.contains(bad), "{err}");
        }
        assert!(Wire::for_url("https://openrouter.ai").unwrap_err().contains(OPENROUTER_DECISIONS_URL));
    }

    /// An endpoint is https, or http on a loopback host; it has a host, and
    /// no user info or query, which would put a secret in config. A refusal
    /// of either never echoes the URL.
    ///
    /// Falsified by a plain-http remote endpoint that validates, or a
    /// refusal that prints the key it found.
    #[test]
    fn an_endpoint_is_https_or_loopback_and_carries_no_secret() {
        assert_eq!(Wire::for_url("http://localhost:9/api/alpha/decisions"), Ok(Wire::OpenRouter));
        assert_eq!(Wire::for_url("http://[::1]:9/v1beta/decisions"), Ok(Wire::Gemini));
        let err = Wire::for_url("http://proxy.test/api/alpha/decisions").unwrap_err();
        assert!(err.contains("https"), "{err}");
        let err = Wire::for_url("file:///api/alpha/decisions").unwrap_err();
        assert!(err.contains("https"), "{err}");
        for (secret, url) in [
            ("hunter2", "https://me:hunter2@openrouter.ai/api/alpha/decisions"),
            ("AIzaSECRET", "https://generativelanguage.googleapis.com/v1beta/decisions?key=AIzaSECRET"),
        ] {
            let err = Wire::for_url(url).unwrap_err();
            assert!(!err.contains(secret), "the refusal echoes the secret: {err}");
            assert!(err.contains("--api-key-file") || err.contains("--api-key-env"), "{err}");
        }
    }

    /// The stored and sent endpoint is the one the wire was read from:
    /// trimmed, with no trailing slash.
    #[test]
    fn an_endpoint_is_normalized() {
        assert_eq!(
            endpoint(" https://openrouter.ai/api/alpha/decisions/ "),
            Ok((Wire::OpenRouter, OPENROUTER_DECISIONS_URL.to_string()))
        );
        let client = Client::new("jev", "https://openrouter.ai/api/alpha/decisions//", "k", Duration::from_secs(5)).unwrap();
        assert_eq!(client.url(), OPENROUTER_DECISIONS_URL);
    }

    #[test]
    fn ipv6_loopback_endpoint_preserves_brackets() {
        assert_eq!(
            endpoint("http://[::1]:9/v1beta/decisions"),
            Ok((Wire::Gemini, "http://[::1]:9/v1beta/decisions".to_string()))
        );
        assert_eq!(
            endpoint("http://[::1]/v1beta/decisions"),
            Ok((Wire::Gemini, "http://[::1]/v1beta/decisions".to_string()))
        );
        let with_port = Client::new("gem", "http://[::1]:9/v1beta/decisions", "k", Duration::from_secs(5)).unwrap();
        assert_eq!(with_port.url(), "http://[::1]:9/v1beta/decisions");
        assert_eq!(with_port.wire(), Wire::Gemini);
        let without_port = Client::new("gem", "http://[::1]/v1beta/decisions", "k", Duration::from_secs(5)).unwrap();
        assert_eq!(without_port.url(), "http://[::1]/v1beta/decisions");
        assert_eq!(without_port.wire(), Wire::Gemini);
    }

    /// The standard key variable is read only at the API's own host and
    /// path; a proxy, or one API's path on the other's host, names its own.
    ///
    /// Falsified by an OpenRouter key sent to a host that is not
    /// openrouter.ai, or a Gemini key sent to openrouter.ai.
    #[test]
    fn the_standard_key_is_read_only_at_its_own_host() {
        assert_eq!(Wire::hosted_key_env(OPENROUTER_DECISIONS_URL), Some("OPENROUTER_API_KEY"));
        assert_eq!(Wire::hosted_key_env("https://openrouter.ai/api/alpha/decisions/"), Some("OPENROUTER_API_KEY"));
        assert_eq!(Wire::hosted_key_env(GEMINI_DECISIONS_URL), Some("GEMINI_API_KEY"));
        for other in [
            "https://proxy.test/api/alpha/decisions",
            "https://openrouter.ai.evil.test/api/alpha/decisions",
            "https://openrouter.ai/v1beta/decisions",
            "https://generativelanguage.googleapis.com/api/alpha/decisions",
            "https://openrouter.ai/proxy/api/alpha/decisions",
            "http://127.0.0.1:9/v1beta/decisions",
        ] {
            assert_eq!(Wire::hosted_key_env(other), None, "{other}");
        }
    }

    #[test]
    fn a_choice_with_a_repeated_label_is_refused() {
        let twice = Choice::new("which", [("a", "x"), ("b", "y"), ("a", "z")]);
        let err = DecisionRequest::new(Wire::OpenRouter, "m", "s", one("q", twice)).unwrap_err();
        assert!(matches!(&err, DecideError::InvalidQuestion { .. }) && err.to_string().contains("\"a\""), "{err}");
    }

    #[test]
    fn a_choice_needs_two_to_255_options_before_any_request() {
        let only = Choice::new("which", [("only", "x")]);
        let err = DecisionRequest::new(Wire::OpenRouter, "m", "s", one("q", only)).unwrap_err();
        assert!(matches!(&err, DecideError::InvalidQuestion { id, .. } if id == "q"), "{err}");
        assert!(err.to_string().contains("2 to 255"), "{err}");
        let many = Choice::new("which", (0..256).map(|i| (i.to_string(), "x")));
        assert!(DecisionRequest::new(Wire::OpenRouter, "m", "s", one("q", many)).is_err());
        let blank_label = Choice::new("which", [(" ", "x"), ("b", "y")]);
        assert!(DecisionRequest::new(Wire::OpenRouter, "m", "s", one("q", blank_label)).is_err());
        let no_instructions = Choice::new("  ", [("a", "x"), ("b", "y")]);
        assert!(DecisionRequest::new(Wire::Gemini, "m", "s", one("q", no_instructions)).is_err());
        assert_eq!(
            DecisionRequest::new(Wire::Gemini, "m", "s", BTreeMap::new()).unwrap_err(),
            DecideError::NoQuestions
        );
    }

    #[test]
    fn an_openrouter_request_sends_state_as_given() {
        let q = Choice::new("which", [("a", "first"), ("b", "second")]);
        let req = DecisionRequest::new(Wire::OpenRouter, "typesafe/jev-1.13", json!({"cmd": "ls"}), one("v", q)).unwrap();
        assert_eq!(
            req.body(),
            json!({
                "model": "typesafe/jev-1.13",
                "state": {"cmd": "ls"},
                "questions": {"v": {"type": "choice", "instructions": "which",
                                    "criteria": {"a": "first", "b": "second"}}}
            })
        );
    }

    #[test]
    fn a_gemini_request_sends_state_as_input_text() {
        let q = Choice::new("which", [("a", "first"), ("b", "second")]);
        let json_state = DecisionRequest::new(Wire::Gemini, "gemini-decision-2", json!({"cmd": "ls"}), one("v", q.clone()))
            .unwrap()
            .body();
        assert_eq!(
            json_state,
            json!({
                "model": "gemini-decision-2",
                "input": "{\n  \"cmd\": \"ls\"\n}",
                "questions": {"v": {"type": "choice", "instructions": "which",
                                    "criteria": {"a": "first", "b": "second"}}}
            })
        );
        let text_state = DecisionRequest::new(Wire::Gemini, "gemini-decision-2", "plain text", one("v", q)).unwrap();
        assert_eq!(text_state.body()["input"], "plain text");
    }

    #[test]
    fn a_gemini_request_accepts_multimodal_input_blocks() {
        let q = Choice::new("which", [("a", "first"), ("b", "second")]);
        let blocks = vec![
            ContentBlock::Text { text: "Inspect this bundle".into() },
            ContentBlock::Image {
                source: MediaSource::Inline { data: "iVBORw==".into(), mime_type: "image/png".into() },
                resolution: Some(MediaResolution::Low),
            },
            ContentBlock::Audio {
                source: MediaSource::Uri { uri: "https://example.com/clip.wav".into(), mime_type: "audio/wav".into() },
            },
            ContentBlock::Video {
                source: MediaSource::Uri { uri: "https://example.com/demo.mp4".into(), mime_type: "video/mp4".into() },
                resolution: Some(MediaResolution::Medium),
            },
            ContentBlock::Document {
                source: MediaSource::Inline { data: "JVBERi0=".into(), mime_type: "application/pdf".into() },
            },
        ];
        let req = DecisionRequest::new(Wire::Gemini, "gemini-decision-2", blocks.clone(), one("v", q.clone())).unwrap();
        assert_eq!(
            req.body()["input"],
            json!([
                {"type": "text", "text": "Inspect this bundle"},
                {"type": "image", "data": "iVBORw==", "mime_type": "image/png", "resolution": "low"},
                {"type": "audio", "uri": "https://example.com/clip.wav", "mime_type": "audio/wav"},
                {"type": "video", "uri": "https://example.com/demo.mp4", "mime_type": "video/mp4", "resolution": "medium"},
                {"type": "document", "data": "JVBERi0=", "mime_type": "application/pdf"},
            ])
        );

        let empty = DecisionRequest::new(Wire::Gemini, "gemini-decision-2", Vec::<ContentBlock>::new(), one("v", q.clone()));
        assert!(matches!(empty, Err(DecideError::InvalidQuestion { .. })));

        let wrong_wire = DecisionRequest::new(Wire::OpenRouter, "typesafe/jev-1.13", blocks, one("v", q));
        assert!(matches!(wrong_wire, Err(DecideError::InvalidQuestion { .. })));
    }

    #[test]
    fn noul_and_score_validate_serialize_and_check_answers() {
        let noul = Noul::new("Is the image blurry?")
            .with_criteria("Noticeably out of focus", "Sharp enough to read");
        assert!(noul.validate("blur").is_ok());
        assert_eq!(
            Question::Noul(noul.clone()).to_map_json(Wire::Gemini),
            json!({
                "type": "noul",
                "instructions": "Is the image blurry?",
                "criteria": {
                    "true_description": "Noticeably out of focus",
                    "false_description": "Sharp enough to read"
                }
            })
        );
        assert!(Noul::new("   ").validate("blur").is_err());

        let ok_noul = NoulAnswer::parse_and_check(&json!({"noul": 0.85, "confidence": 0.92}), "blur").unwrap();
        assert!((ok_noul.noul - 0.85).abs() < 1e-12);
        assert!(NoulAnswer::parse_and_check(&json!({"noul": 1.2}), "blur").is_err());

        let score = Score::new("Rate severity", ["low", "medium", "high"]);
        assert!(score.validate("sev").is_ok());
        assert_eq!(
            Question::Score(score.clone()).to_map_json(Wire::Gemini),
            json!({
                "type": "score",
                "instructions": "Rate severity",
                "criteria": ["low", "medium", "high"]
            })
        );
        assert!(Score::new("Rate severity", ["only one"]).validate("sev").is_err());
        assert!(Score::new("Rate severity", ["low", "  "]).validate("sev").is_err());

        let ok_score = ScoreAnswer::parse_and_check(
            &json!({
                "score": 1.4,
                "probabilities": {"0": 0.1, "1": 0.4, "2": 0.5},
                "legend": {"0": "low", "1": "medium", "2": "high"},
                "confidence": 0.8
            }),
            "sev",
            &score,
        )
        .unwrap();
        assert!((ok_score.score - 1.4).abs() < 1e-12);
        assert!(ScoreAnswer::parse_and_check(
            &json!({"score": 1.0, "probabilities": {"0": 0.5, "1": 0.5}}),
            "sev",
            &score,
        )
        .is_err());
        assert!(ScoreAnswer::parse_and_check(
            &json!({"score": 1.0, "probabilities": {"0": 0.2, "1": 0.2, "2": 0.2}}),
            "sev",
            &score,
        )
        .is_err());
    }

    #[test]
    fn from_cas_media_maps_wire_types_and_falls_back_to_markers() {
        let m4a = ContentBlock::from_cas_media("h1", "audio/x-m4a", Some("AAAA"), None);
        assert_eq!(
            m4a.to_gemini_json(),
            json!({"type": "audio", "data": "AAAA", "mime_type": "audio/m4a"})
        );
        let wav = ContentBlock::from_cas_media("h2", "audio/x-wav", Some("BBBB"), None);
        assert_eq!(
            wav.to_gemini_json(),
            json!({"type": "audio", "data": "BBBB", "mime_type": "audio/wav"})
        );
        let png = ContentBlock::from_cas_media("h3", "image/png", Some("CCCC"), Some(MediaResolution::High));
        assert_eq!(
            png.to_gemini_json(),
            json!({"type": "image", "data": "CCCC", "mime_type": "image/png", "resolution": "high"})
        );
        let pdf = ContentBlock::from_cas_media("h4", "application/pdf", Some("DDDD"), None);
        assert_eq!(
            pdf.to_gemini_json(),
            json!({"type": "document", "data": "DDDD", "mime_type": "application/pdf"})
        );
        let missing = ContentBlock::from_cas_media("h5", "audio/wav", None, None);
        assert!(matches!(missing, ContentBlock::Text { text } if text.contains("h5") && text.contains("not found")));
        let bad_type = ContentBlock::from_cas_media("h6", "application/octet-stream", Some("EEEE"), None);
        assert!(matches!(bad_type, ContentBlock::Text { text } if text.contains("h6")));
    }

    #[test]
    fn mixed_gemini_request_and_response_parse_all_question_types() {
        let questions = BTreeMap::from([
            ("section".to_string(), Question::Choice(Choice::new("which section?", [("verse", "v"), ("chorus", "c")]))),
            ("clipping".to_string(), Question::Noul(Noul::new("does it clip?").with_criteria("yes", "no"))),
            ("energy".to_string(), Question::Score(Score::new("how intense?", ["low", "mid", "high"]))),
            ("bonus".to_string(), Question::Noul(Noul::new("optional check?").optional())),
            ("opt_score".to_string(), Question::Score(Score::new("optional score?", ["a", "b"]).optional())),
        ]);
        let req = DecisionRequest::new(Wire::Gemini, "gemini-decision-2", "bass + drums loop", questions.clone()).unwrap();
        let body = req.body();
        assert_eq!(body["questions"]["section"]["type"], "choice");
        assert_eq!(body["questions"]["clipping"]["type"], "noul");
        assert_eq!(body["questions"]["energy"]["type"], "score");

        let reply = r#"{
            "answers": {
                "section": {"type": "choice", "choice": "chorus", "probabilities": {"verse": 0.2, "chorus": 0.8}, "confidence": 0.8},
                "clipping": {"type": "noul", "noul": 0.12, "confidence": 0.91},
                "energy": {"type": "score", "score": 1.6, "probabilities": {"0": 0.1, "1": 0.2, "2": 0.7}, "confidence": 0.85},
                "opt_score": {"type": "score", "score": 99.0, "probabilities": {"0": 0.5, "1": 0.5, "2": 0.0}}
            },
            "usage": {"input_tokens": 120, "output_tokens": 0}
        }"#;
        let parsed = DecisionResponse::parse(reply, &req).unwrap();
        assert_eq!(parsed.answers["section"].as_choice().unwrap().choice, "chorus");
        assert!((parsed.answers["clipping"].as_noul().unwrap().noul - 0.12).abs() < 1e-12);
        assert!((parsed.answers["energy"].as_score().unwrap().score - 1.6).abs() < 1e-12);
        assert!(!parsed.answers.contains_key("bonus"), "omitted optional noul drops cleanly");
        assert!(!parsed.answers.contains_key("opt_score"), "malformed optional score drops cleanly");
    }

    #[test]
    fn empty_criteria_and_media_fields_are_refused() {
        assert!(Noul::new("ok?").with_criteria("  ", "no").validate("n").is_err());
        assert!(Noul::new("ok?").with_criteria("yes", "").validate("n").is_err());

        let q = one("v", Choice::new("which", [("a", "1"), ("b", "2")]));
        for bad in [
            vec![ContentBlock::Text { text: "   ".into() }],
            vec![ContentBlock::Image {
                source: MediaSource::Inline { data: "".into(), mime_type: "image/png".into() },
                resolution: None,
            }],
            vec![ContentBlock::Audio {
                source: MediaSource::Inline { data: "AAAA".into(), mime_type: " ".into() },
            }],
            vec![ContentBlock::Video {
                source: MediaSource::Uri { uri: "".into(), mime_type: "video/mp4".into() },
                resolution: None,
            }],
        ] {
            assert!(
                DecisionRequest::new(Wire::Gemini, "gemini-decision-2", bad, q.clone()).is_err(),
                "empty content block field must be refused"
            );
        }
    }

    /// OpenRouter's reply to a choice, as a live probe recorded it.
    const OPENROUTER_REPLY: &str = r#"{"model":"typesafe/jev-1.13-20260917","answers":{
      "verdict":{"type":"choice","choice":"risky","probabilities":{"safe":0,"other":0,"risky":1},"confidence":1}},
      "usage":{"input_tokens":399,"output_tokens":72,"cost":0.000016758},
      "id":"gen-dec-1","provider":"TypeSafe"}"#;

    /// Gemini's reply to a choice, as a live probe recorded it.
    const GEMINI_REPLY: &str = r#"{"answers":{
      "verdict":{"confidence":0.89,"choice":"risky","probabilities":{"safe":0.06,"other":0.05,"risky":0.89},"type":"choice"}},
      "usage":{"total_tokens":295,"total_input_tokens":295,"input_tokens_by_modality":[{"modality":"text","tokens":295}],"total_output_tokens":0}}"#;

    fn request(wire: Wire) -> DecisionRequest {
        DecisionRequest::new(wire, "asked-model", "x", one("verdict", verdict())).unwrap()
    }

    #[test]
    fn the_probed_replies_parse_and_check() {
        let r = DecisionResponse::parse(OPENROUTER_REPLY, &request(Wire::OpenRouter)).unwrap();
        assert_eq!(r.model, "typesafe/jev-1.13-20260917");
        assert_eq!(r.usage, DecisionUsage { input_tokens: 399, output_tokens: 72, cost: Some(0.000016758), ..Default::default() });
        assert_eq!(r.id.as_deref(), Some("gen-dec-1"));
        assert_eq!(r.answers["verdict"].as_choice().unwrap().p("risky"), Some(1.0));

        let g = DecisionResponse::parse(GEMINI_REPLY, &request(Wire::Gemini)).unwrap();
        assert_eq!(g.model, "asked-model", "Gemini names no model, so it is the one asked for");
        assert_eq!(g.usage, DecisionUsage { input_tokens: 295, output_tokens: 0, cost: None, ..Default::default() });
        assert_eq!(g.answers["verdict"].confidence(), Some(0.89));
        assert_eq!(g.answers["verdict"].as_choice().unwrap().p("safe"), Some(0.06));
    }

    /// Each way a reply can fail to match its question, and the text that
    /// names it.
    #[test]
    fn a_reply_that_does_not_match_the_question_is_an_error() {
        let base: serde_json::Value = serde_json::from_str(OPENROUTER_REPLY).unwrap();
        let cases: Vec<(&str, Box<dyn Fn(&mut serde_json::Value)>, &str)> = vec![
            ("missing", Box::new(|v| v["answers"] = json!({})), "no answer"),
            ("another kind", Box::new(|v| v["answers"]["verdict"] = json!({"type": "noul", "noul": 0.5})), "noul"),
            ("invented label", Box::new(|v| v["answers"]["verdict"]["choice"] = json!("invented")), "invented"),
            (
                "an option with no probability",
                Box::new(|v| v["answers"]["verdict"]["probabilities"] = json!({"safe": 0, "risky": 1})),
                "\"other\"",
            ),
            (
                "a probability for a label not asked",
                Box::new(|v| v["answers"]["verdict"]["probabilities"]["extra"] = json!(0)),
                "\"extra\"",
            ),
            ("a probability above 1", Box::new(|v| v["answers"]["verdict"]["probabilities"]["safe"] = json!(1.5)), "1.5"),
            ("an unasked question", Box::new(|v| v["answers"]["extra"] = v["answers"]["verdict"].clone()), "not asked"),
        ];
        for (case, edit, needle) in cases {
            let mut v = base.clone();
            edit(&mut v);
            let err = DecisionResponse::parse(&v.to_string(), &request(Wire::OpenRouter)).unwrap_err();
            assert!(matches!(err, DecideError::Mismatch { .. }), "{case}: {err}");
            assert!(err.to_string().contains(needle), "{case}: {err}");
        }
        let err = DecisionResponse::parse("<html>", &request(Wire::OpenRouter)).unwrap_err();
        assert!(matches!(err, DecideError::Unreadable(_)), "{err}");
    }

    /// Probabilities that do not sum to 1, a chosen label that is not the
    /// most likely, and a confidence outside 0 to 1 are each a mismatch.
    #[test]
    fn an_answer_must_be_a_distribution_whose_choice_is_its_argmax() {
        let req = request(Wire::OpenRouter);
        let with = |answer: serde_json::Value| json!({"answers": {"verdict": answer}}).to_string();
        let ok = with(json!({"type": "choice", "choice": "risky", "probabilities": {"safe": 0.2, "other": 0.2, "risky": 0.6}}));
        assert!(DecisionResponse::parse(&ok, &req).is_ok());
        let tie = with(json!({"type": "choice", "choice": "safe", "probabilities": {"safe": 0.4, "other": 0.2, "risky": 0.4}}));
        assert!(DecisionResponse::parse(&tie, &req).is_ok(), "a tied top label may be chosen");
        for (bad, want) in [
            (json!({"type": "choice", "choice": "risky", "probabilities": {"safe": 0.5, "other": 0.5, "risky": 0.5}}), "sum"),
            (json!({"type": "choice", "choice": "safe", "probabilities": {"safe": 0.1, "other": 0.1, "risky": 0.8}}), "most likely"),
            (json!({"type": "choice", "choice": "risky", "probabilities": {"safe": 0.0, "other": 0.0, "risky": 1.0},
                    "confidence": 1.5}), "confidence"),
        ] {
            let err = DecisionResponse::parse(&with(bad), &req).unwrap_err();
            assert!(matches!(&err, DecideError::Mismatch { .. }) && err.to_string().contains(want), "{want}: {err}");
        }
    }

    #[test]
    fn retryable_includes_request_timeout_conflict_and_too_early() {
        for status in [408, 409, 425] {
            assert!(DecideError::Provider { status, message: String::new() }.retryable(), "{status}");
        }
    }

    #[test]
    fn the_provider_message_is_extracted_or_kept_raw() {
        assert_eq!(
            provider_message(r#"{"error":{"message":"Model typesafe/nope does not exist","code":400}}"#),
            "Model typesafe/nope does not exist"
        );
        assert_eq!(provider_message("<html>bad gateway</html>"), "<html>bad gateway</html>");
    }

    #[test]
    fn retryable_separates_busy_from_refused() {
        assert!(DecideError::Provider { status: 429, message: String::new() }.retryable());
        assert!(DecideError::Provider { status: 503, message: String::new() }.retryable());
        assert!(!DecideError::Provider { status: 400, message: String::new() }.retryable());
        assert!(!DecideError::Mismatch { id: "q".into(), why: String::new() }.retryable());
    }

    #[test]
    fn a_key_that_is_not_a_header_value_is_refused() {
        let err = Client::new("jev", OPENROUTER_DECISIONS_URL, "sk\nx", Duration::from_secs(5)).unwrap_err();
        assert!(matches!(err, LlmError::AuthError(_)), "{err:?}");
        let err = Client::new("jev", "https://openrouter.ai/api/v1", "sk", Duration::from_secs(5)).unwrap_err();
        assert!(matches!(err, LlmError::InvalidRequest(_)), "{err:?}");
    }

    /// One OpenRouter call end to end: the path, the bearer key, the body,
    /// and the checked answer.
    #[tokio::test]
    async fn an_openrouter_call_sends_the_key_and_returns_the_answer() {
        let (base, seen) = serve(vec![reply(200, OPENROUTER_REPLY)]).await;
        let client = Client::new("jev", &format!("{base}/api/alpha/decisions"), "sk-or", Duration::from_secs(5)).unwrap();
        let answer = client
            .choose("typesafe/jev-1.13", json!("cmd: rm -rf /"), "verdict", &verdict(), Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(answer.choice, "risky");
        let seen = seen.lock().unwrap();
        let req = &seen[0];
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/api/alpha/decisions"));
        assert_eq!(req.header("authorization"), Some("Bearer sk-or"));
        assert_eq!(req.header("x-goog-api-key"), None);
        assert_eq!(req.header("user-agent"), Some(http_user_agent()));
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["state"], "cmd: rm -rf /");
        assert_eq!(body["questions"]["verdict"]["criteria"]["risky"], "r");
    }

    #[tokio::test]
    async fn a_gemini_call_sends_the_goog_key_and_input() {
        let (base, seen) = serve(vec![reply(200, GEMINI_REPLY)]).await;
        let client = Client::new("gem", &format!("{base}/v1beta/decisions"), "AIza", Duration::from_secs(5)).unwrap();
        let answer = client
            .choose("gemini-decision-2", json!("cmd: ls"), "verdict", &verdict(), Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(answer.p("risky"), Some(0.89));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].header("x-goog-api-key"), Some("AIza"));
        assert_eq!(seen[0].header("authorization"), None);
        let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(body["input"], "cmd: ls");
        assert!(body.get("state").is_none(), "{body}");
    }

    /// The provider's validation error comes back verbatim, and an invalid
    /// question never reaches the provider.
    #[tokio::test]
    async fn provider_errors_pass_through_and_bad_questions_send_nothing() {
        let zod = r#"[{"code":"invalid_type","path":["questions","v","criteria"],"message":"Required"}]"#;
        let body = json!({"error": {"message": zod, "code": 400}}).to_string();
        let (base, seen) = serve(vec![reply(400, body)]).await;
        let client = Client::new("jev", &format!("{base}/api/alpha/decisions"), "k", Duration::from_secs(5)).unwrap();
        let err = client.choose("m", json!("s"), "v", &verdict(), Duration::from_secs(5), None).await.unwrap_err();
        assert_eq!(err, DecideError::Provider { status: 400, message: zod.into() });
        assert!(!err.retryable());

        let one_option = Choice::new("which", [("only", "x")]);
        let err = client.choose("m", json!("s"), "v", &one_option, Duration::from_secs(5), None).await.unwrap_err();
        assert!(matches!(err, DecideError::InvalidQuestion { .. }), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 1, "the invalid question sent nothing");
    }

    /// A redirect is not followed, so the key header never reaches the
    /// host it points at.
    ///
    /// Falsified by reqwest's default policy, which follows it and keeps
    /// `x-goog-api-key`.
    #[tokio::test]
    async fn a_redirect_is_refused_and_the_key_stays_home() {
        let (elsewhere, followed) = serve(vec![reply(200, GEMINI_REPLY)]).await;
        let moved = kaijutsu_council::test_server::Reply {
            headers: vec![("location", format!("{elsewhere}/v1beta/decisions"))],
            ..reply(307, "")
        };
        let (base, _) = serve(vec![moved]).await;
        let client = Client::new("gem", &format!("{base}/v1beta/decisions"), "AIza", Duration::from_secs(5)).unwrap();
        let err = client.choose("gemini-decision-2", json!("s"), "verdict", &verdict(), Duration::from_secs(5), None).await.unwrap_err();
        assert!(matches!(err, DecideError::Provider { status: 307, .. }), "{err}");
        assert!(followed.lock().unwrap().is_empty(), "the redirect was followed");
    }

    #[tokio::test]
    async fn a_reply_past_the_body_cap_is_unreadable() {
        let (base, _) = serve(vec![reply(200, "x".repeat(MAX_REPLY_BYTES + 1))]).await;
        let client = Client::new("jev", &format!("{base}/api/alpha/decisions"), "k", Duration::from_secs(5)).unwrap();
        let err = client.choose("m", json!("s"), "verdict", &verdict(), Duration::from_secs(5), None).await.unwrap_err();
        assert!(matches!(&err, DecideError::Unreadable(why) if why.contains("larger than")), "{err}");
    }

    #[tokio::test]
    async fn a_reply_past_the_body_cap_keeps_its_head_and_a_marker() {
        let (base, _) = serve(vec![reply(200, "x".repeat(MAX_REPLY_BYTES + 5))]).await;
        let client = Client::new("jev", &format!("{base}/api/alpha/decisions"), "k", Duration::from_secs(5)).unwrap();
        let decided = client.decide_kept("m", json!("s"), one("verdict", verdict()), Duration::from_secs(5), None).await;
        assert!(matches!(&decided.result, Err(DecideError::Unreadable(_))));
        let raw = decided.raw.expect("the head of the reply is kept");
        assert!(raw.starts_with("xxxx") && raw.contains("[truncated"), "{}", &raw[raw.len().saturating_sub(80)..]);
        assert_eq!(raw.matches('x').count(), MAX_REPLY_BYTES);
    }

    #[tokio::test]
    async fn a_slow_provider_times_out_at_the_callers_bound() {
        let slow = kaijutsu_council::test_server::Reply { delay: Duration::from_secs(5), ..reply(200, OPENROUTER_REPLY) };
        let (base, _) = serve(vec![slow]).await;
        let client = Client::new("jev", &format!("{base}/api/alpha/decisions"), "k", Duration::from_secs(30)).unwrap();
        let started = std::time::Instant::now();
        let err = client.choose("m", json!("s"), "verdict", &verdict(), Duration::from_millis(200), None).await.unwrap_err();
        assert!(matches!(err, DecideError::Timeout(_)), "{err}");
        assert!(err.retryable());
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[test]
    fn optional_questions_do_not_fail_required_answers_when_omitted_or_malformed() {
        let mut questions = BTreeMap::new();
        questions.insert(
            "verdict".to_string(),
            Question::Choice(Choice::new("ok?", [("allow", "yes"), ("ask", "human"), ("report", "stop")])),
        );
        questions.insert(
            "vibe".to_string(),
            Question::Choice(Choice::new("weather?", [("flow", "cruising"), ("probe", "digging")]).optional()),
        );
        let req = DecisionRequest::new(Wire::OpenRouter, "jev", json!("state"), questions).unwrap();

        let both = r#"{"model":"jev-1","answers":{
            "verdict":{"type":"choice","choice":"allow","probabilities":{"allow":0.95,"ask":0.04,"report":0.01}},
            "vibe":{"type":"choice","choice":"flow","probabilities":{"flow":0.7,"probe":0.3}}
        }}"#;
        let parsed = DecisionResponse::parse(both, &req).unwrap();
        assert_eq!(parsed.answers["verdict"].as_choice().unwrap().choice, "allow");
        assert_eq!(parsed.answers["vibe"].as_choice().unwrap().choice, "flow");

        let missing_vibe = r#"{"model":"jev-1","answers":{
            "verdict":{"type":"choice","choice":"allow","probabilities":{"allow":0.95,"ask":0.04,"report":0.01}}
        }}"#;
        let parsed = DecisionResponse::parse(missing_vibe, &req).unwrap();
        assert_eq!(parsed.answers["verdict"].as_choice().unwrap().choice, "allow");
        assert!(!parsed.answers.contains_key("vibe"));

        let bad_vibe = r#"{"model":"jev-1","answers":{
            "verdict":{"type":"choice","choice":"allow","probabilities":{"allow":0.95,"ask":0.04,"report":0.01}},
            "vibe":{"type":"choice","choice":"bogus","probabilities":{"bogus":1.0}}
        }}"#;
        let parsed = DecisionResponse::parse(bad_vibe, &req).unwrap();
        assert_eq!(parsed.answers["verdict"].as_choice().unwrap().choice, "allow");
        assert!(!parsed.answers.contains_key("vibe"));
    }

    /// OpenAI's reply to a choice, as a live OpenAI Decisions probe returns it.
    const OPENAI_REPLY: &str = r#"{"model":"gpt-6-luna","answers":[
      {"type":"choice","name":"verdict","choice":"risky",
       "probabilities":[{"value":"safe","probability":0.0},{"value":"other","probability":0.0},{"value":"risky","probability":1.0}],
       "confidence":1.0}],
      "usage":{"input_tokens":145,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
               "output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":145}}"#;

    #[test]
    fn the_url_path_picks_the_openai_wire() {
        assert_eq!(Wire::for_url(OPENAI_DECISIONS_URL), Ok(Wire::OpenAi));
        assert_eq!(Wire::for_url("http://127.0.0.1:9/v1/decisions/"), Ok(Wire::OpenAi));
        assert_eq!(Wire::for_url("https://proxy.test/openai/v1/decisions"), Ok(Wire::OpenAi));
        assert_eq!(Wire::OpenAi.label(), "OpenAI Decisions API");
        assert_eq!(Wire::OpenAi.standard_env_var(), "OPENAI_API_KEY");
        assert_eq!(Wire::OpenAi.models(), vec!["gpt-6-luna"]);
        let err = Wire::for_url("https://api.openai.com/v1").unwrap_err();
        assert!(err.contains(OPENAI_DECISIONS_URL), "{err}");
    }

    /// `OPENAI_API_KEY` is the standard key only at api.openai.com's own endpoint.
    ///
    /// Falsified by an OpenAI key read for a proxy or a keyless gateway.
    #[test]
    fn the_openai_standard_key_is_read_only_at_its_own_host() {
        assert_eq!(Wire::hosted_key_env(OPENAI_DECISIONS_URL), Some("OPENAI_API_KEY"));
        assert_eq!(Wire::hosted_key_env("https://api.openai.com/v1/decisions/"), Some("OPENAI_API_KEY"));
        for other in [
            "https://proxy.test/v1/decisions",
            "https://api.openai.com.evil.test/v1/decisions",
            "https://api.openai.com/proxy/v1/decisions",
            "https://api.openai.com/api/alpha/decisions",
            "http://127.0.0.1:9/v1/decisions",
            "http://gateway.test/v1/decisions",
        ] {
            assert_eq!(Wire::hosted_key_env(other), None, "{other}");
        }
    }

    /// Plain http to a remote host validates only when the caller allows it,
    /// and the strict reader still refuses it.
    ///
    /// Falsified by `endpoint` or `Wire::for_url` accepting a remote http URL.
    #[test]
    fn plain_http_to_a_remote_host_needs_the_keyless_allowance() {
        let gateway = "http://gateway.test/v1/decisions/";
        let err = Wire::for_url(gateway).unwrap_err();
        assert!(err.contains("https"), "{err}");
        assert!(endpoint_with_plain_http(gateway, false).is_err());
        assert_eq!(
            endpoint_with_plain_http(gateway, true),
            Ok((Wire::OpenAi, "http://gateway.test/v1/decisions".to_string()))
        );
        assert_eq!(Wire::for_url_with_plain_http(gateway, true), Ok(Wire::OpenAi));
        assert!(Wire::for_url_with_plain_http(gateway, false).is_err());
        // The allowance is for plain http only: a secret in the URL and other schemes stay refused.
        assert!(endpoint_with_plain_http("http://me:pw@gw.test/v1/decisions", true).is_err());
        assert!(endpoint_with_plain_http("ftp://gw.test/v1/decisions", true).is_err());
        assert!(endpoint_with_plain_http("http://gw.test/not/decisions", true).is_err());
    }

    #[test]
    fn an_openai_request_sends_input_text_and_array_questions() {
        let q = Choice::new("which", [("a", "first"), ("b", "second")]);
        let req = DecisionRequest::new(Wire::OpenAi, "gpt-6-luna", json!({"cmd": "ls"}), one("department", q.clone())).unwrap();
        assert_eq!(
            req.body(),
            json!({
                "model": "gpt-6-luna",
                "input": "{\n  \"cmd\": \"ls\"\n}",
                "questions": [{"type": "choice", "name": "department", "instructions": "which",
                               "choices": [{"value": "a", "description": "first"},
                                           {"value": "b", "description": "second"}]}]
            })
        );
        let text = DecisionRequest::new(Wire::OpenAi, "gpt-6-luna", "I was charged twice for my order.", one("department", q)).unwrap();
        assert_eq!(text.body()["input"], "I was charged twice for my order.");
        assert!(text.body().get("state").is_none());
    }

    #[test]
    fn the_openai_reply_parses_and_checks() {
        let r = DecisionResponse::parse(OPENAI_REPLY, &request(Wire::OpenAi)).unwrap();
        assert_eq!(r.model, "gpt-6-luna");
        assert_eq!(
            r.usage,
            DecisionUsage { input_tokens: 145, output_tokens: 0, cached_tokens: Some(0), cache_write_tokens: Some(0), cost: None }
        );
        assert_eq!(r.id, None);
        assert_eq!(r.answers["verdict"].as_choice().unwrap().choice, "risky");
        assert_eq!(r.answers["verdict"].as_choice().unwrap().p("risky"), Some(1.0));
        assert_eq!(r.answers["verdict"].as_choice().unwrap().p("safe"), Some(0.0));
        assert_eq!(r.answers["verdict"].confidence(), Some(1.0));
    }

    /// Each way an OpenAI reply can fail to match its question.
    #[test]
    fn an_openai_reply_that_does_not_match_the_question_is_an_error() {
        let base: serde_json::Value = serde_json::from_str(OPENAI_REPLY).unwrap();
        let cases: Vec<(&str, Box<dyn Fn(&mut serde_json::Value)>, &str)> = vec![
            ("missing", Box::new(|v| v["answers"] = json!([])), "no answer"),
            ("another kind", Box::new(|v| v["answers"][0] = json!({"type": "noul", "name": "verdict"})), "noul"),
            ("invented label", Box::new(|v| v["answers"][0]["choice"] = json!("invented")), "invented"),
            ("an unasked question", Box::new(|v| v["answers"][0]["name"] = json!("extra")), "not asked"),
            (
                "a duplicate answer name",
                Box::new(|v| {
                    let first = v["answers"][0].clone();
                    v["answers"].as_array_mut().unwrap().push(first);
                }),
                "twice",
            ),
            (
                "a duplicate probability value",
                Box::new(|v| v["answers"][0]["probabilities"][1]["value"] = json!("safe")),
                "\"safe\"",
            ),
            (
                "an option with no probability",
                Box::new(|v| {
                    v["answers"][0]["probabilities"].as_array_mut().unwrap().pop();
                }),
                "\"risky\"",
            ),
            (
                "a probability for a label not asked",
                Box::new(|v| {
                    v["answers"][0]["probabilities"].as_array_mut().unwrap().push(json!({"value": "extra", "probability": 0}));
                }),
                "\"extra\"",
            ),
            ("a probability above 1", Box::new(|v| v["answers"][0]["probabilities"][0]["probability"] = json!(1.5)), "1.5"),
            ("a distribution not summing to 1", Box::new(|v| v["answers"][0]["probabilities"][0]["probability"] = json!(0.5)), "sum"),
            ("a confidence above 1", Box::new(|v| v["answers"][0]["confidence"] = json!(1.5)), "confidence"),
        ];
        for (case, edit, needle) in cases {
            let mut v = base.clone();
            edit(&mut v);
            let err = DecisionResponse::parse(&v.to_string(), &request(Wire::OpenAi)).unwrap_err();
            assert!(matches!(err, DecideError::Mismatch { .. }), "{case}: {err}");
            assert!(err.to_string().contains(needle), "{case}: {err}");
        }
        for (case, edit) in [
            ("a missing name", Box::new(|v: &mut serde_json::Value| { v["answers"][0].as_object_mut().unwrap().remove("name"); })
                as Box<dyn Fn(&mut serde_json::Value)>),
            ("a non-string name", Box::new(|v| v["answers"][0]["name"] = json!(7))),
            ("a non-object answer", Box::new(|v| v["answers"][0] = json!("verdict"))),
        ] {
            let mut v = base.clone();
            edit(&mut v);
            let err = DecisionResponse::parse(&v.to_string(), &request(Wire::OpenAi)).unwrap_err();
            assert!(matches!(err, DecideError::Unreadable(_)), "{case}: {err}");
            assert!(err.to_string().contains("name"), "{case}: {err}");
        }
    }

    /// Each wire reads only its own reply shape.
    ///
    /// Falsified by an OpenAI request that accepts a map-shaped reply, or an
    /// OpenRouter or Gemini request that accepts an array-shaped one.
    #[test]
    fn a_reply_in_another_wires_shape_is_refused() {
        for wire in [Wire::OpenRouter, Wire::Gemini] {
            let err = DecisionResponse::parse(OPENAI_REPLY, &request(wire)).unwrap_err();
            assert!(matches!(err, DecideError::Unreadable(_)), "{wire:?}: {err}");
        }
        for reply in [OPENROUTER_REPLY, GEMINI_REPLY] {
            let err = DecisionResponse::parse(reply, &request(Wire::OpenAi)).unwrap_err();
            assert!(matches!(err, DecideError::Unreadable(_)), "{err}");
        }
        // Array answers with map probabilities, and map answers with array probabilities.
        let mut mixed: serde_json::Value = serde_json::from_str(OPENAI_REPLY).unwrap();
        mixed["answers"][0]["probabilities"] = json!({"safe": 0, "other": 0, "risky": 1});
        let err = DecisionResponse::parse(&mixed.to_string(), &request(Wire::OpenAi)).unwrap_err();
        assert!(matches!(err, DecideError::Mismatch { .. }), "{err}");
        let mut mixed: serde_json::Value = serde_json::from_str(OPENROUTER_REPLY).unwrap();
        mixed["answers"]["verdict"]["probabilities"] =
            json!([{"value": "safe", "probability": 0}, {"value": "other", "probability": 0}, {"value": "risky", "probability": 1}]);
        let err = DecisionResponse::parse(&mixed.to_string(), &request(Wire::OpenRouter)).unwrap_err();
        assert!(matches!(err, DecideError::Mismatch { .. }), "{err}");
    }

    #[test]
    fn openai_optional_questions_do_not_fail_required_answers() {
        let mut questions = BTreeMap::new();
        questions.insert("verdict".to_string(), Question::Choice(Choice::new("ok?", [("allow", "yes"), ("ask", "human"), ("report", "stop")])));
        questions.insert("vibe".to_string(), Question::Choice(Choice::new("weather?", [("flow", "cruising"), ("probe", "digging")]).optional()));
        let req = DecisionRequest::new(Wire::OpenAi, "gpt-6-luna", json!("state"), questions).unwrap();
        let verdict = r#"{"type":"choice","name":"verdict","choice":"allow","probabilities":[
            {"value":"allow","probability":0.95},{"value":"ask","probability":0.04},{"value":"report","probability":0.01}]}"#;
        let reply = |vibe: &str| format!(r#"{{"model":"gpt-6-luna","answers":[{verdict}{vibe}]}}"#);

        let good = reply(r#",{"type":"choice","name":"vibe","choice":"flow","probabilities":[
            {"value":"flow","probability":0.7},{"value":"probe","probability":0.3}]}"#);
        assert_eq!(DecisionResponse::parse(&good, &req).unwrap().answers["vibe"].as_choice().unwrap().choice, "flow");

        let missing = DecisionResponse::parse(&reply(""), &req).unwrap();
        assert_eq!(missing.answers["verdict"].as_choice().unwrap().choice, "allow");
        assert!(!missing.answers.contains_key("vibe"));

        for bad in [
            // an invented label
            r#",{"type":"choice","name":"vibe","choice":"bogus","probabilities":[{"value":"bogus","probability":1.0}]}"#,
            // a repeated probability value
            r#",{"type":"choice","name":"vibe","choice":"flow","probabilities":[
                {"value":"flow","probability":0.5},{"value":"flow","probability":0.5}]}"#,
            // another shape of probabilities
            r#",{"type":"choice","name":"vibe","choice":"flow","probabilities":{"flow":0.7,"probe":0.3}}"#,
        ] {
            let parsed = DecisionResponse::parse(&reply(bad), &req).unwrap();
            assert_eq!(parsed.answers["verdict"].as_choice().unwrap().choice, "allow");
            assert!(!parsed.answers.contains_key("vibe"), "{bad}");
        }

        // A duplicate name or an unnamed answer fails the whole reply, optional or not.
        let twice = reply(r#",{"type":"choice","name":"vibe","choice":"flow","probabilities":[
            {"value":"flow","probability":0.7},{"value":"probe","probability":0.3}]},{"type":"choice","name":"vibe"}"#);
        assert!(matches!(DecisionResponse::parse(&twice, &req).unwrap_err(), DecideError::Mismatch { .. }));
        let unnamed = reply(r#",{"type":"choice"}"#);
        assert!(matches!(DecisionResponse::parse(&unnamed, &req).unwrap_err(), DecideError::Unreadable(_)));
    }

    #[test]
    fn a_keyed_client_refuses_remote_plain_http_and_a_keyless_one_allows_it() {
        let gateway = "http://gateway.test/v1/decisions";
        let err = Client::new("oa", gateway, "sk", Duration::from_secs(5)).unwrap_err();
        assert!(matches!(&err, LlmError::InvalidRequest(m) if m.contains("https")), "{err:?}");
        let keyless = Client::keyless("oa", gateway, Duration::from_secs(5)).unwrap();
        assert_eq!((keyless.url(), keyless.wire()), (gateway, Wire::OpenAi));
        // Keyless still refuses a URL that is no Decisions endpoint, and a key-in-URL.
        assert!(Client::keyless("oa", "http://gateway.test/v1", Duration::from_secs(5)).is_err());
        assert!(Client::keyless("oa", "http://me:pw@gateway.test/v1/decisions", Duration::from_secs(5)).is_err());
        // A keyless client built with the allowance off keeps the strict rule.
        assert!(Client::keyless_with_plain_http("oa", gateway, false, Duration::from_secs(5)).is_err());
        assert!(Client::keyless_with_plain_http("oa", "https://gw.test/v1/decisions", false, Duration::from_secs(5)).is_ok());
    }

    /// One OpenAI call end to end: the path, the bearer key, the body, and
    /// the checked answer.
    #[tokio::test]
    async fn an_openai_call_sends_the_bearer_key_and_array_questions() {
        let (base, seen) = serve(vec![reply(200, OPENAI_REPLY)]).await;
        let client = Client::new("oa", &format!("{base}/v1/decisions"), "sk-oa", Duration::from_secs(5)).unwrap();
        let answer = client
            .choose("gpt-6-luna", json!("cmd: ls"), "verdict", &verdict(), Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(answer.choice, "risky");
        let seen = seen.lock().unwrap();
        let req = &seen[0];
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/v1/decisions"));
        assert_eq!(req.header("authorization"), Some("Bearer sk-oa"));
        assert_eq!(req.header("x-goog-api-key"), None);
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["input"], "cmd: ls");
        assert_eq!(body["questions"][0]["name"], "verdict");
        assert_eq!(body["questions"][0]["choices"][0]["value"], "other");
        assert!(body.get("state").is_none(), "{body}");
    }

    /// A call made for a context names it as the session, with the context
    /// header and no turn; a call made for none sends neither.
    ///
    /// Falsified by a decisions request that drops the origin, which leaves
    /// the gateway's session column empty.
    #[tokio::test]
    async fn a_call_for_a_context_names_it_as_the_session() {
        let (base, seen) = serve(vec![reply(200, OPENAI_REPLY), reply(200, OPENAI_REPLY)]).await;
        let client = Client::keyless("gw", &format!("{base}/v1/decisions"), Duration::from_secs(5)).unwrap();
        let context = kaijutsu_types::ContextId::new();
        for origin in [Some(Origin::context(context)), None] {
            client.choose("gpt-6-luna", json!("s"), "verdict", &verdict(), Duration::from_secs(5), origin).await.unwrap();
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].header("x-session-id"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-kaijutsu-context"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-kaijutsu-turn"), None);
        assert_eq!(seen[1].header("x-session-id"), None);
        assert_eq!(seen[1].header("x-kaijutsu-context"), None);
    }

    /// A call made inside a traced span carries its W3C `traceparent`.
    ///
    /// Falsified by a decisions request built without the trace headers,
    /// which leaves the gateway's span an orphan.
    #[tokio::test]
    async fn a_call_carries_its_callers_trace() {
        use crate::llm::session::testing::{trace_id, traced};
        let (base, seen) = serve(vec![reply(200, OPENAI_REPLY)]).await;
        let client = Client::keyless("gw", &format!("{base}/v1/decisions"), Duration::from_secs(5)).unwrap();
        let (answer, trace) =
            traced(client.choose("gpt-6-luna", json!("s"), "verdict", &verdict(), Duration::from_secs(5), None)).await;
        answer.unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].header("traceparent").map(trace_id), Some(trace.as_str()));
    }

    /// A keyless client sends no credential header on any wire.
    ///
    /// Falsified by a placeholder bearer or an `x-goog-api-key` on a keyless call.
    #[tokio::test]
    async fn a_keyless_call_sends_no_auth_header() {
        for (path, reply_body, model) in [
            ("/v1/decisions", OPENAI_REPLY, "gpt-6-luna"),
            ("/api/alpha/decisions", OPENROUTER_REPLY, "typesafe/jev-1.13"),
            ("/v1beta/decisions", GEMINI_REPLY, "gemini-decision-2"),
        ] {
            let (base, seen) = serve(vec![reply(200, reply_body)]).await;
            let client = Client::keyless("gw", &format!("{base}{path}"), Duration::from_secs(5)).unwrap();
            let answer = client.choose(model, json!("s"), "verdict", &verdict(), Duration::from_secs(5), None).await.unwrap();
            assert_eq!(answer.choice, "risky", "{path}");
            let seen = seen.lock().unwrap();
            assert_eq!(seen[0].header("authorization"), None, "{path}");
            assert_eq!(seen[0].header("x-goog-api-key"), None, "{path}");
            assert_eq!(seen[0].path, path);
        }
    }

    // ── Every question type on every wire ──────────────────────────────

    /// The three questions of the providers' multiple-question examples.
    fn three_types() -> BTreeMap<String, Question> {
        BTreeMap::from([
            ("is_defect".to_string(), Question::Noul(Noul::new("Does the message describe a defect?"))),
            (
                "next_action".to_string(),
                Question::Choice(Choice::new("What next?", [("human_escalation", ""), ("instant_refund", "Refund.")])),
            ),
            ("severity".to_string(), Question::Score(Score::new("How severe?", ["Cosmetic", "Workaround", "Blocked"]))),
        ])
    }

    /// One call with all three question types through `wire`'s endpoint,
    /// answered by `answer`. Returns the response and the body sent.
    async fn ask_three(path: &str, model: &str, answer: &str) -> (DecisionResponse, serde_json::Value) {
        let (base, seen) = serve(vec![reply(200, answer)]).await;
        let client = Client::new("b", &format!("{base}{path}"), "k", Duration::from_secs(5)).unwrap();
        let response = client.decide(model, "x", three_types(), Duration::from_secs(5), None).await.unwrap();
        let body = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        (response, body)
    }

    #[tokio::test]
    async fn openai_takes_mixed_questions_as_predicate_choice_and_score() {
        let answer = r#"{"model":"gpt-6-luna","answers":[
            {"type":"predicate","name":"is_defect","probability":0.95},
            {"type":"choice","name":"next_action","choice":"instant_refund","probabilities":[
                {"value":"human_escalation","probability":0.05},{"value":"instant_refund","probability":0.95}],"confidence":0.93},
            {"type":"score","name":"severity","score":1.1,"probabilities":[
                {"value":0,"label":"Cosmetic","probability":0.1},{"value":1,"label":"Workaround","probability":0.7},
                {"value":2,"label":"Blocked","probability":0.2}],"confidence":0.55}],
            "usage":{"input_tokens":42,"output_tokens":0,"total_tokens":42}}"#;
        let (r, body) = ask_three("/v1/decisions", "gpt-6-luna", answer).await;
        assert_eq!(body["questions"][0], json!({"type": "predicate", "name": "is_defect",
            "instructions": "Does the message describe a defect?"}));
        assert_eq!(body["questions"][2], json!({"type": "score", "name": "severity", "instructions": "How severe?",
            "levels": [{"label": "Cosmetic"}, {"label": "Workaround"}, {"label": "Blocked"}]}));
        assert_eq!(r.answers["is_defect"].as_noul().unwrap().noul, 0.95);
        assert_eq!(r.answers["next_action"].as_choice().unwrap().choice, "instant_refund");
        let score = r.answers["severity"].as_score().unwrap();
        assert_eq!(score.score, 1.1);
        assert_eq!(score.probabilities["1"], 0.7);
        assert_eq!(score.legend["2"], "Blocked");
    }

    #[tokio::test]
    async fn openrouter_takes_mixed_questions() {
        let answer = r#"{"model":"typesafe/jev-1.14-20261014","answers":{
            "is_defect":{"type":"noul","noul":0.05},
            "next_action":{"type":"choice","choice":"instant_refund","probabilities":{"instant_refund":1,"human_escalation":0},"confidence":1},
            "severity":{"type":"score","score":1.89,"legend":{"0":"Cosmetic","1":"Workaround","2":"Blocked"},
                "probabilities":{"0":0,"1":0.11,"2":0.89},"confidence":0.84}},
            "usage":{"input_tokens":475,"output_tokens":74,"cost":0.00001995},"id":"gen-dec-1","provider":"TypeSafe"}"#;
        let (r, body) = ask_three("/api/alpha/decisions", "typesafe/jev-1.14", answer).await;
        assert_eq!(body["questions"]["is_defect"], json!({"type": "noul", "instructions": "Does the message describe a defect?"}));
        assert_eq!(body["questions"]["severity"]["criteria"], json!(["Cosmetic", "Workaround", "Blocked"]));
        assert_eq!(r.answers["is_defect"].as_noul().unwrap().noul, 0.05);
        assert_eq!(r.answers["is_defect"].confidence(), None);
        assert_eq!(r.answers["severity"].as_score().unwrap().score, 1.89);
    }

    /// Gemini's documented replies round to two decimals, so a distribution
    /// may sum to 1.01, and Decision 2 uses the whole of 0 to 1.
    #[tokio::test]
    async fn gemini_takes_mixed_questions_and_its_documented_rounding() {
        let answer = r#"{"answers":{
            "is_defect":{"type":"noul","noul":0.997,"confidence":0.997},
            "next_action":{"type":"choice","choice":"instant_refund",
                "probabilities":{"instant_refund":0.996,"human_escalation":0.004},"confidence":0.996},
            "severity":{"type":"score","score":1.12,"legend":{"0":"Cosmetic","1":"Workaround","2":"Blocked"},
                "probabilities":{"0":0.03,"1":0.83,"2":0.15},"confidence":0.73}},
            "usage":{"total_input_tokens":324,"total_output_tokens":0,"total_tokens":324}}"#;
        let (r, _) = ask_three("/v1beta/decisions", "gemini-decision-2", answer).await;
        assert_eq!(r.answers["is_defect"].as_noul().unwrap().noul, 0.997);
        assert_eq!(r.answers["severity"].as_score().unwrap().score, 1.12);
    }

    #[test]
    fn yes_no_criteria_take_each_apis_field_names() {
        let q = one_noul(Noul::new("Is it a defect?").with_criteria("broken", "preference"));
        let body = |wire| DecisionRequest::new(wire, "m", "s", q.clone()).map(|r| r.body());
        assert_eq!(
            body(Wire::Gemini).unwrap()["questions"]["q"]["criteria"],
            json!({"true_description": "broken", "false_description": "preference"})
        );
        assert_eq!(
            body(Wire::OpenRouter).unwrap()["questions"]["q"]["criteria"],
            json!({"true": "broken", "false": "preference"})
        );
        // A predicate has no criteria field, so they ride in its instructions.
        assert_eq!(
            body(Wire::OpenAi).unwrap()["questions"][0],
            json!({"type": "predicate", "name": "q",
                "instructions": "Is it a defect?\nYes means: broken\nNo means: preference"})
        );
        let mut yes_only = Noul::new("Is it a defect?");
        yes_only.true_criteria = Some("broken".into());
        let req = DecisionRequest::new(Wire::OpenAi, "m", "s", one_noul(yes_only)).unwrap();
        assert_eq!(req.body()["questions"][0]["instructions"], "Is it a defect?\nYes means: broken");
    }

    fn one_noul(q: Noul) -> BTreeMap<String, Question> {
        BTreeMap::from([("q".to_string(), Question::Noul(q))])
    }

    fn refusal_of(wire: Wire, model: &str, questions: BTreeMap<String, Question>) -> String {
        DecisionRequest::new(wire, model, "s", questions).unwrap_err().to_string()
    }

    #[test]
    fn each_apis_limits_are_refused_before_sending() {
        let many = |n: usize| -> BTreeMap<String, Question> {
            (0..n).map(|i| (format!("q{i}"), Question::Noul(Noul::new("?")))).collect()
        };
        assert!(DecisionRequest::new(Wire::OpenAi, "gpt-6-luna", "s", many(400)).is_ok());
        assert!(refusal_of(Wire::OpenAi, "gpt-6-luna", many(401)).contains("400"));
        assert!(DecisionRequest::new(Wire::Gemini, "m", "s", many(1000)).is_ok());
        assert!(refusal_of(Wire::Gemini, "m", many(1001)).contains("1000"));

        let levels = |n: usize| -> BTreeMap<String, Question> {
            BTreeMap::from([("q".to_string(), Question::Score(Score::new("?", (0..n).map(|i| format!("l{i}")))))])
        };
        for (wire, model) in [(Wire::OpenAi, "gpt-6-luna"), (Wire::OpenRouter, "typesafe/jev-1.14")] {
            assert!(DecisionRequest::new(wire, model, "s", levels(10)).is_ok());
            assert!(refusal_of(wire, model, levels(11)).contains("10"), "{model}");
        }
        assert!(DecisionRequest::new(Wire::Gemini, "m", "s", levels(255)).is_ok());
        assert!(refusal_of(Wire::Gemini, "m", levels(256)).contains("255"));
    }

    #[test]
    fn gemini_key_and_option_name_rules_are_refused_before_sending() {
        let choice = |id: &str, label: &str| {
            BTreeMap::from([(id.to_string(), Question::Choice(Choice::new("which", [(label, "x"), ("b", "y")])))])
        };
        let ok = |id: &str, label: &str| DecisionRequest::new(Wire::Gemini, "m", "s", choice(id, label)).is_ok();
        assert!(ok(&"k".repeat(64), "two words"));
        assert!(ok("a_b-9", &"é".repeat(128)));
        for id in ["", "has space", "dot.ted", &"k".repeat(65)] {
            assert!(refusal_of(Wire::Gemini, "m", choice(id, "a")).contains("[A-Za-z0-9_-]"), "{id:?}");
        }
        for label in [" lead", "trail ", "tab\there", "no\u{a0}break", &"x".repeat(129)] {
            assert!(refusal_of(Wire::Gemini, "m", choice("q", label)).contains("128"), "{label:?}");
        }
        // The rules are Gemini's alone.
        assert!(DecisionRequest::new(Wire::OpenRouter, "m", "s", choice("dot.ted", " lead")).is_ok());
        assert!(DecisionRequest::new(Wire::OpenAi, "m", "s", choice("dot.ted", " lead")).is_ok());
    }

    /// OpenAI levels are matched by index. A label echoed in other words does
    /// not fail the reply, and the legend keeps the levels as sent.
    #[test]
    fn an_openai_score_level_is_matched_by_index_not_label() {
        let q = BTreeMap::from([("s".to_string(), Question::Score(Score::new("?", ["lo", "hi"])))]);
        let req = DecisionRequest::new(Wire::OpenAi, "m", "s", q).unwrap();
        let body = r#"{"answers":[{"type":"score","name":"s","score":0.75,"probabilities":[
            {"value":1,"label":"High","probability":0.75},{"value":0,"probability":0.25}]}]}"#;
        let r = DecisionResponse::parse(body, &req).unwrap();
        let score = r.answers["s"].as_score().unwrap();
        assert_eq!((score.probabilities["0"], score.probabilities["1"]), (0.25, 0.75));
        assert_eq!((score.legend["0"].as_str(), score.legend["1"].as_str()), ("lo", "hi"));
    }

    /// A score answer must cover exactly the levels asked, sum to 1, and lie
    /// on the scale.
    #[test]
    fn a_score_answer_that_does_not_match_its_levels_is_refused() {
        let q = BTreeMap::from([("s".to_string(), Question::Score(Score::new("?", ["lo", "hi"])))]);
        let openai = DecisionRequest::new(Wire::OpenAi, "m", "s", q.clone()).unwrap();
        let entry = |v: serde_json::Value, l: &str, p: f64| json!({"value": v, "label": l, "probability": p});
        let cases = [
            (2.0, vec![entry(json!(0), "lo", 0.5), entry(json!(1), "hi", 0.5)]),
            (0.5, vec![entry(json!(0), "lo", 0.5), entry(json!(0), "lo", 0.5)]),
            (0.5, vec![entry(json!(0), "lo", 0.5), entry(json!(2), "hi", 0.5)]),
            (0.5, vec![entry(json!(0), "lo", 1.0)]),
        ];
        for (score, probabilities) in cases {
            let body = json!({"answers": [{"type": "score", "name": "s", "score": score, "probabilities": probabilities}]});
            let err = DecisionResponse::parse(&body.to_string(), &openai).unwrap_err();
            assert!(matches!(err, DecideError::Mismatch { .. }), "{body}: {err}");
        }
        let map = DecisionRequest::new(Wire::OpenRouter, "m", "s", q).unwrap();
        for probabilities in [json!({"0": 0.5, "7": 0.5}), json!({"0": 1.5, "1": -0.5}), json!({"0": 0.4, "1": 0.4})] {
            let body = json!({"answers": {"s": {"type": "score", "score": 0.5, "probabilities": probabilities}}});
            let err = DecisionResponse::parse(&body.to_string(), &map).unwrap_err();
            assert!(matches!(err, DecideError::Mismatch { .. }), "{body}: {err}");
        }
    }

    /// OpenAI and OpenRouter answer a declined question with type `refusal`,
    /// beside the answers to the others.
    #[test]
    fn a_refusal_is_its_own_answer_state() {
        for (wire, body) in [
            (Wire::OpenAi, r#"{"answers":[{"type":"refusal","name":"is_defect"},
                {"type":"refusal","name":"next_action"},
                {"type":"score","name":"severity","score":1,"probabilities":[
                    {"value":0,"label":"Cosmetic","probability":0},{"value":1,"label":"Workaround","probability":1},
                    {"value":2,"label":"Blocked","probability":0}],"confidence":1}]}"#),
            (Wire::OpenRouter, r#"{"answers":{"is_defect":{"type":"refusal"},"next_action":{"type":"refusal"},
                "severity":{"type":"score","score":1,"probabilities":{"0":0,"1":1,"2":0}}}}"#),
        ] {
            let req = DecisionRequest::new(wire, "m", "s", three_types()).unwrap();
            let r = DecisionResponse::parse(body, &req).unwrap();
            assert_eq!(r.answers["is_defect"], Answer::Refused);
            assert_eq!(r.answers["next_action"], Answer::Refused);
            assert!(r.answers["next_action"].as_choice().is_none());
            assert_eq!(r.answers["severity"].as_score().unwrap().score, 1.0);
        }
    }

    #[tokio::test]
    async fn choosing_a_refused_question_is_a_refusal_error() {
        let (base, _) = serve(vec![reply(200, r#"{"model":"gpt-6-luna","answers":[{"type":"refusal","name":"verdict"}]}"#)]).await;
        let client = Client::new("oa", &format!("{base}/v1/decisions"), "k", Duration::from_secs(5)).unwrap();
        let err = client.choose("gpt-6-luna", "x", "verdict", &verdict(), Duration::from_secs(5), None).await.unwrap_err();
        assert_eq!(err, DecideError::Refused { id: "verdict".into() });
        assert!(!err.retryable());
    }

    /// Gemini's documented block: HTTP 400 with a safety code. The API
    /// reference also gives a reply with `prompt_feedback` and no answers.
    #[tokio::test]
    async fn a_gemini_input_block_is_its_own_error() {
        let refused = r#"{"error":{"code":"safety","message":"Request blocked due to safety violations (harmful content). Please modify your input and retry."}}"#;
        let feedback = r#"{"prompt_feedback":{"block_reason":"prohibited_content"},"answers":{},"usage":{"total_input_tokens":9}}"#;
        let other = r#"{"error":{"code":"invalid_argument","message":"bad key"}}"#;
        let (base, _) = serve(vec![reply(400, refused), reply(200, feedback), reply(400, other)]).await;
        let client = Client::new("gem", &format!("{base}/v1beta/decisions"), "k", Duration::from_secs(5)).unwrap();
        let question = verdict();
        let ask = || client.choose("gemini-decision-2", "x", "verdict", &question, Duration::from_secs(5), None);
        let err = ask().await.unwrap_err();
        assert!(matches!(&err, DecideError::Blocked { code, message } if code == "safety" && message.contains("harmful")), "{err}");
        assert!(!err.retryable());
        let err = ask().await.unwrap_err();
        assert!(matches!(&err, DecideError::Blocked { code, .. } if code == "prohibited_content"), "{err}");
        let err = ask().await.unwrap_err();
        assert!(matches!(err, DecideError::Provider { status: 400, .. }), "{err}");
    }

    /// A safety code or a moderation flag rejects the input; a bad key, an
    /// unknown model or a malformed request is a failed call.
    #[tokio::test]
    async fn an_input_block_on_the_openai_shaped_wires_is_its_own_error() {
        let moderated = r#"{"error":{"code":403,"message":"flagged","metadata":{"reasons":["violence"]}}}"#;
        let policy = r#"{"error":{"type":"invalid_request_error","code":"cyber_policy","message":"flagged"}}"#;
        let unknown_model = r#"{"error":{"message":"Model typesafe/nope does not exist","code":400}}"#;
        let bad_key = r#"{"error":{"code":"invalid_api_key","message":"no"}}"#;
        let (base, _) = serve(vec![reply(403, moderated), reply(400, policy), reply(400, unknown_model), reply(401, bad_key)]).await;
        let client = Client::new("jev", &format!("{base}/api/alpha/decisions"), "k", Duration::from_secs(5)).unwrap();
        let question = verdict();
        let ask = || client.choose("m", "x", "verdict", &question, Duration::from_secs(5), None);
        for code in ["moderation", "cyber_policy"] {
            let err = ask().await.unwrap_err();
            assert!(matches!(&err, DecideError::Blocked { code: got, .. } if got == code), "{err}");
        }
        for status in [400, 401] {
            let err = ask().await.unwrap_err();
            assert!(matches!(err, DecideError::Provider { status: got, .. } if got == status), "{err}");
        }
    }

    /// Cached input as each API reports it: OpenAI and OpenRouter under
    /// `input_tokens_details`, Gemini as `total_cached_tokens`.
    #[test]
    fn cached_input_tokens_are_read_where_reported() {
        let usage = |v: serde_json::Value| serde_json::from_value::<DecisionUsage>(v).unwrap();
        let openai = usage(json!({"input_tokens": 2000, "output_tokens": 0, "total_tokens": 2000,
            "input_tokens_details": {"cached_tokens": 1024, "cache_write_tokens": 512},
            "output_tokens_details": {"reasoning_tokens": 0}}));
        assert_eq!((openai.cached_tokens, openai.cache_write_tokens), (Some(1024), Some(512)));
        let openrouter = usage(json!({"input_tokens": 128, "output_tokens": 0, "cost": 0.0000384,
            "input_tokens_details": {"cached_tokens": 64}}));
        assert_eq!((openrouter.cached_tokens, openrouter.cache_write_tokens), (Some(64), None));
        let gemini = usage(json!({"total_input_tokens": 100, "total_output_tokens": 0, "total_cached_tokens": 25}));
        assert_eq!(gemini.cached_tokens, Some(25));
        assert_eq!(usage(json!({"input_tokens": 1})).cached_tokens, None);
    }

    /// OpenRouter documents `/api/v1/decisions` as well as the alpha path,
    /// which ends like OpenAI's.
    #[test]
    fn openrouters_v1_endpoint_speaks_the_openrouter_wire() {
        let v1 = "https://openrouter.ai/api/v1/decisions";
        assert_eq!(Wire::for_url(v1), Ok(Wire::OpenRouter));
        assert_eq!(Wire::hosted_key_env(v1), Some("OPENROUTER_API_KEY"));
        assert_eq!(Wire::for_url("https://proxy.test/api/v1/decisions"), Ok(Wire::OpenAi));
    }
}
