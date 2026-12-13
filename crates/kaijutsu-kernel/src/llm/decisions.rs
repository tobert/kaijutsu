//! Hosted Decisions API client (`gate` slot only; no chat turns).
//!
//! Speaks OpenRouter (`state`), Gemini (`input`), and OpenAI (`input`, array
//! `questions`) endpoints; validates 2–255 `choice` options locally and
//! rejects mismatched or out-of-range probability responses.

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

/// Google's Gemini Decisions endpoint.
pub const GEMINI_DECISIONS_URL: &str = "https://generativelanguage.googleapis.com/v1beta/decisions";

/// OpenAI's Decisions endpoint.
pub const OPENAI_DECISIONS_URL: &str = "https://api.openai.com/v1/decisions";

/// The largest reply body read; a longer one is unreadable.
pub const MAX_REPLY_BYTES: usize = 1 << 20;

/// How far a choice's probabilities may sum from 1.
pub const PROBABILITY_SUM_TOLERANCE: f64 = 1e-3;

/// Read a decisions endpoint: its wire, from the end of its path
/// (`/api/alpha/decisions` is OpenRouter, `/v1beta/decisions` is Gemini,
/// `/v1/decisions` is OpenAI), and the URL as it is stored and sent, trimmed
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
    let wire = if path.ends_with("/api/alpha/decisions") {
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
            OPENROUTER_DECISIONS_URL => Some(Self::OpenRouter.standard_env_var()),
            GEMINI_DECISIONS_URL => Some(Self::Gemini.standard_env_var()),
            OPENAI_DECISIONS_URL => Some(Self::OpenAi.standard_env_var()),
            _ => None,
        }
    }

    /// The models this wire is known to serve.
    pub fn models(self) -> Vec<&'static str> {
        match self {
            Self::OpenRouter => vec!["typesafe/jev-1.13", "~typesafe/jev-latest"],
            Self::Gemini => vec!["gemini-decision-1"],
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
    fn validate(&self, id: &str) -> Result<(), DecideError> {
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

/// A checked request: one model, the state, and the questions, on one wire.
#[derive(Debug, Clone)]
pub struct DecisionRequest {
    wire: Wire,
    model: String,
    state: serde_json::Value,
    questions: BTreeMap<String, Choice>,
}

impl DecisionRequest {
    /// Builds a request, refusing an empty question map or any invalid question.
    pub fn new(
        wire: Wire,
        model: impl Into<String>,
        state: serde_json::Value,
        questions: BTreeMap<String, Choice>,
    ) -> Result<Self, DecideError> {
        if questions.is_empty() {
            return Err(DecideError::NoQuestions);
        }
        for (id, q) in &questions {
            q.validate(id)?;
        }
        Ok(Self { wire, model: model.into(), state, questions })
    }

    /// The JSON body for this request's wire. Gemini and OpenAI read their
    /// context as text, so a JSON `state` goes as its pretty-printed text and
    /// a string `state` as itself. OpenAI's `questions` is an array of
    /// `{type, name, instructions, choices}`.
    pub fn body(&self) -> serde_json::Value {
        let input_text = || match &self.state {
            serde_json::Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).expect("a JSON value serializes"),
        };
        if self.wire == Wire::OpenAi {
            let questions: Vec<serde_json::Value> = self
                .questions
                .iter()
                .map(|(id, q)| {
                    let choices: Vec<serde_json::Value> = q
                        .options
                        .iter()
                        .map(|(label, meaning)| serde_json::json!({"value": label, "description": meaning}))
                        .collect();
                    serde_json::json!({
                        "type": "choice",
                        "name": id,
                        "instructions": q.instructions,
                        "choices": choices,
                    })
                })
                .collect();
            return serde_json::json!({
                "model": self.model,
                "input": input_text(),
                "questions": questions,
            });
        }
        let questions: serde_json::Map<String, serde_json::Value> = self
            .questions
            .iter()
            .map(|(id, q)| {
                let question = serde_json::json!({
                    "type": "choice",
                    "instructions": q.instructions,
                    "criteria": q.options,
                });
                (id.clone(), question)
            })
            .collect();
        match self.wire {
            Wire::OpenRouter => serde_json::json!({
                "model": self.model,
                "state": self.state,
                "questions": questions,
            }),
            Wire::Gemini => serde_json::json!({
                "model": self.model,
                "input": input_text(),
                "questions": questions,
            }),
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
    /// they sum to 1 within [`PROBABILITY_SUM_TOLERANCE`]; the label is the
    /// most likely option (a tie may pick either); and a confidence, when
    /// given, is from 0 to 1.
    fn check(&self, id: &str, question: &Choice) -> Result<(), DecideError> {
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
        if (sum - 1.0).abs() > PROBABILITY_SUM_TOLERANCE {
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
    #[serde(default)]
    cost: Option<f64>,
}

impl From<RawUsage> for DecisionUsage {
    fn from(r: RawUsage) -> Self {
        Self {
            input_tokens: r.input_tokens.or(r.total_input_tokens).unwrap_or(0),
            output_tokens: r.output_tokens.or(r.total_output_tokens).unwrap_or(0),
            cost: r.cost,
        }
    }
}

/// What a decisions call produced: the checked answers or the failure, and
/// the reply body when one arrived.
#[derive(Debug)]
pub struct Decided {
    pub raw: Option<String>,
    pub result: Result<DecisionResponse, DecideError>,
}

/// The provider's reply, checked against the request that produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResponse {
    /// The versioned model that answered, such as
    /// `typesafe/jev-1.13-20260917`. Gemini names none, so it is the model
    /// asked for.
    pub model: String,
    pub answers: BTreeMap<String, ChoiceAnswer>,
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
            answers: serde_json::Value,
            #[serde(default)]
            usage: DecisionUsage,
            #[serde(default)]
            id: Option<String>,
        }
        let raw: Raw = serde_json::from_str(body).map_err(|e| DecideError::Unreadable(e.to_string()))?;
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
            let Some(value) = raw_answers.get(id) else {
                if question.optional {
                    continue;
                }
                return Err(mismatch(id, "the reply has no answer for it".into()));
            };
            let kind = value.get("type").and_then(|t| t.as_str()).unwrap_or("(none)");
            if kind != "choice" {
                if question.optional {
                    continue;
                }
                return Err(mismatch(id, format!("asked for a choice answer, got type {kind}")));
            }
            let answer = match ChoiceAnswer::read(req.wire, value) {
                Ok(a) => a,
                Err(_) if question.optional => continue,
                Err(e) => return Err(mismatch(id, format!("the choice answer could not be read: {e}"))),
            };
            if let Err(e) = answer.check(id, question) {
                if question.optional {
                    continue;
                }
                return Err(e);
            }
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
    #[error("question {id:?} is invalid: {why}")]
    InvalidQuestion { id: String, why: String },
    /// The provider refused or failed the request. `message` is its own text.
    #[error("the decisions provider answered HTTP {status}: {message}")]
    Provider { status: u16, message: String },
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

    /// Asks `questions` about `state` of `model`, and returns the checked
    /// answers. The call, its wait for an endpoint slot included, ends after
    /// `timeout` or the backend's request timeout, whichever is shorter. A
    /// call made for a context names it in the session headers
    /// ([`crate::llm::session`]).
    pub async fn decide(
        &self,
        model: &str,
        state: serde_json::Value,
        questions: BTreeMap<String, Choice>,
        timeout: Duration,
        origin: Option<Origin>,
    ) -> Result<DecisionResponse, DecideError> {
        self.decide_kept(model, state, questions, timeout, origin).await.result
    }

    /// [`Self::decide`], also returning the reply body as the provider sent
    /// it whenever one arrived, whether or not it parsed.
    pub async fn decide_kept(
        &self,
        model: &str,
        state: serde_json::Value,
        questions: BTreeMap<String, Choice>,
        timeout: Duration,
        origin: Option<Origin>,
    ) -> Decided {
        let mut raw = None;
        let result = self.decide_into(model, state, questions, timeout, origin, &mut raw).await;
        Decided { raw, result }
    }

    async fn decide_into(
        &self,
        model: &str,
        state: serde_json::Value,
        questions: BTreeMap<String, Choice>,
        timeout: Duration,
        origin: Option<Origin>,
        raw: &mut Option<String>,
    ) -> Result<DecisionResponse, DecideError> {
        let req = DecisionRequest::new(self.wire, model, state, questions)?;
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
        if truncated {
            return Err(DecideError::Unreadable(format!("the reply is larger than {MAX_REPLY_BYTES} bytes")));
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
        state: serde_json::Value,
        id: &str,
        question: &Choice,
        timeout: Duration,
        origin: Option<Origin>,
    ) -> Result<ChoiceAnswer, DecideError> {
        let mut response =
            self.decide(model, state, BTreeMap::from([(id.to_string(), question.clone())]), timeout, origin).await?;
        response
            .answers
            .remove(id)
            .ok_or_else(|| DecideError::Mismatch { id: id.to_string(), why: "the reply has no answer for it".into() })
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

    fn one(id: &str, q: Choice) -> BTreeMap<String, Choice> {
        BTreeMap::from([(id.to_string(), q)])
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
        let err = DecisionRequest::new(Wire::OpenRouter, "m", "s".into(), one("q", twice)).unwrap_err();
        assert!(matches!(&err, DecideError::InvalidQuestion { .. }) && err.to_string().contains("\"a\""), "{err}");
    }

    #[test]
    fn a_choice_needs_two_to_255_options_before_any_request() {
        let only = Choice::new("which", [("only", "x")]);
        let err = DecisionRequest::new(Wire::OpenRouter, "m", "s".into(), one("q", only)).unwrap_err();
        assert!(matches!(&err, DecideError::InvalidQuestion { id, .. } if id == "q"), "{err}");
        assert!(err.to_string().contains("2 to 255"), "{err}");
        let many = Choice::new("which", (0..256).map(|i| (i.to_string(), "x")));
        assert!(DecisionRequest::new(Wire::OpenRouter, "m", "s".into(), one("q", many)).is_err());
        let blank_label = Choice::new("which", [(" ", "x"), ("b", "y")]);
        assert!(DecisionRequest::new(Wire::OpenRouter, "m", "s".into(), one("q", blank_label)).is_err());
        let no_instructions = Choice::new("  ", [("a", "x"), ("b", "y")]);
        assert!(DecisionRequest::new(Wire::Gemini, "m", "s".into(), one("q", no_instructions)).is_err());
        assert_eq!(
            DecisionRequest::new(Wire::Gemini, "m", "s".into(), BTreeMap::new()).unwrap_err(),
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
        let json_state = DecisionRequest::new(Wire::Gemini, "gemini-decision-1", json!({"cmd": "ls"}), one("v", q.clone()))
            .unwrap()
            .body();
        assert_eq!(
            json_state,
            json!({
                "model": "gemini-decision-1",
                "input": "{\n  \"cmd\": \"ls\"\n}",
                "questions": {"v": {"type": "choice", "instructions": "which",
                                    "criteria": {"a": "first", "b": "second"}}}
            })
        );
        let text_state = DecisionRequest::new(Wire::Gemini, "gemini-decision-1", "plain text".into(), one("v", q)).unwrap();
        assert_eq!(text_state.body()["input"], "plain text");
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
        DecisionRequest::new(wire, "asked-model", "x".into(), one("verdict", verdict())).unwrap()
    }

    #[test]
    fn the_probed_replies_parse_and_check() {
        let r = DecisionResponse::parse(OPENROUTER_REPLY, &request(Wire::OpenRouter)).unwrap();
        assert_eq!(r.model, "typesafe/jev-1.13-20260917");
        assert_eq!(r.usage, DecisionUsage { input_tokens: 399, output_tokens: 72, cost: Some(0.000016758) });
        assert_eq!(r.id.as_deref(), Some("gen-dec-1"));
        assert_eq!(r.answers["verdict"].p("risky"), Some(1.0));

        let g = DecisionResponse::parse(GEMINI_REPLY, &request(Wire::Gemini)).unwrap();
        assert_eq!(g.model, "asked-model", "Gemini names no model, so it is the one asked for");
        assert_eq!(g.usage, DecisionUsage { input_tokens: 295, output_tokens: 0, cost: None });
        assert_eq!(g.answers["verdict"].confidence, Some(0.89));
        assert_eq!(g.answers["verdict"].p("safe"), Some(0.06));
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
            .choose("gemini-decision-1", json!("cmd: ls"), "verdict", &verdict(), Duration::from_secs(5), None)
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
        let err = client.choose("gemini-decision-1", json!("s"), "verdict", &verdict(), Duration::from_secs(5), None).await.unwrap_err();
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
            Choice::new("ok?", [("allow", "yes"), ("ask", "human"), ("report", "stop")]),
        );
        questions.insert(
            "vibe".to_string(),
            Choice::new("weather?", [("flow", "cruising"), ("probe", "digging")]).optional(),
        );
        let req = DecisionRequest::new(Wire::OpenRouter, "jev", json!("state"), questions).unwrap();

        let both = r#"{"model":"jev-1","answers":{
            "verdict":{"type":"choice","choice":"allow","probabilities":{"allow":0.95,"ask":0.04,"report":0.01}},
            "vibe":{"type":"choice","choice":"flow","probabilities":{"flow":0.7,"probe":0.3}}
        }}"#;
        let parsed = DecisionResponse::parse(both, &req).unwrap();
        assert_eq!(parsed.answers["verdict"].choice, "allow");
        assert_eq!(parsed.answers["vibe"].choice, "flow");

        let missing_vibe = r#"{"model":"jev-1","answers":{
            "verdict":{"type":"choice","choice":"allow","probabilities":{"allow":0.95,"ask":0.04,"report":0.01}}
        }}"#;
        let parsed = DecisionResponse::parse(missing_vibe, &req).unwrap();
        assert_eq!(parsed.answers["verdict"].choice, "allow");
        assert!(!parsed.answers.contains_key("vibe"));

        let bad_vibe = r#"{"model":"jev-1","answers":{
            "verdict":{"type":"choice","choice":"allow","probabilities":{"allow":0.95,"ask":0.04,"report":0.01}},
            "vibe":{"type":"choice","choice":"bogus","probabilities":{"bogus":1.0}}
        }}"#;
        let parsed = DecisionResponse::parse(bad_vibe, &req).unwrap();
        assert_eq!(parsed.answers["verdict"].choice, "allow");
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
        let text = DecisionRequest::new(Wire::OpenAi, "gpt-6-luna", "I was charged twice for my order.".into(), one("department", q)).unwrap();
        assert_eq!(text.body()["input"], "I was charged twice for my order.");
        assert!(text.body().get("state").is_none());
    }

    #[test]
    fn the_openai_reply_parses_and_checks() {
        let r = DecisionResponse::parse(OPENAI_REPLY, &request(Wire::OpenAi)).unwrap();
        assert_eq!(r.model, "gpt-6-luna");
        assert_eq!(r.usage, DecisionUsage { input_tokens: 145, output_tokens: 0, cost: None });
        assert_eq!(r.id, None);
        assert_eq!(r.answers["verdict"].choice, "risky");
        assert_eq!(r.answers["verdict"].p("risky"), Some(1.0));
        assert_eq!(r.answers["verdict"].p("safe"), Some(0.0));
        assert_eq!(r.answers["verdict"].confidence, Some(1.0));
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
        questions.insert("verdict".to_string(), Choice::new("ok?", [("allow", "yes"), ("ask", "human"), ("report", "stop")]));
        questions.insert("vibe".to_string(), Choice::new("weather?", [("flow", "cruising"), ("probe", "digging")]).optional());
        let req = DecisionRequest::new(Wire::OpenAi, "gpt-6-luna", json!("state"), questions).unwrap();
        let verdict = r#"{"type":"choice","name":"verdict","choice":"allow","probabilities":[
            {"value":"allow","probability":0.95},{"value":"ask","probability":0.04},{"value":"report","probability":0.01}]}"#;
        let reply = |vibe: &str| format!(r#"{{"model":"gpt-6-luna","answers":[{verdict}{vibe}]}}"#);

        let good = reply(r#",{"type":"choice","name":"vibe","choice":"flow","probabilities":[
            {"value":"flow","probability":0.7},{"value":"probe","probability":0.3}]}"#);
        assert_eq!(DecisionResponse::parse(&good, &req).unwrap().answers["vibe"].choice, "flow");

        let missing = DecisionResponse::parse(&reply(""), &req).unwrap();
        assert_eq!(missing.answers["verdict"].choice, "allow");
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
            assert_eq!(parsed.answers["verdict"].choice, "allow");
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
            ("/v1beta/decisions", GEMINI_REPLY, "gemini-decision-1"),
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
}
