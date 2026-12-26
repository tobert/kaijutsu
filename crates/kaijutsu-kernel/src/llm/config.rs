//! LLM backend configuration — the in-memory shapes DB rows resolve into.
//!
//! Model config is SQL-native (`backends` / `backend_models` / `model_aliases` /
//! `embedding_config`). `BackendConfig` pairs a free-form unique `name` with a
//! closed [`BackendKind`], and stores only env-var names or file paths (no secrets).

use std::collections::HashMap;

use crate::secret_source::read_secret_file;

use serde::{Deserialize, Serialize};

/// Wire dialect a backend speaks (`mock` is gated on `cfg(test)` / `test-mock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    /// Anthropic Messages API (`llm/claude/`).
    Anthropic,
    /// DeepSeek preset with required auth and V4 reasoning-echo handling (`llm/deepseek/`).
    DeepSeek,
    /// Alibaba Model Studio preset (`base_url` selects Token Plan vs workspace).
    Alibaba,
    /// OpenAI-compatible `/chat/completions` endpoint (requires `base_url`).
    OpenAi,
    /// OpenAI Chat Completions semantics at a configured endpoint.
    #[serde(rename = "openai-chat")]
    OpenAiChat,
    /// OpenAI Responses over HTTP at a configured endpoint.
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// OpenAI Responses API on a signed-in ChatGPT plan (no key or `base_url`).
    #[serde(rename = "chatgpt")]
    ChatGpt,
    /// Nagaya (/v1/nagaya) server (chat turns, gate decisions, embeddings; requires `base_url`).
    Council,
    /// Google Gemini API (defaults to Google AI Studio; optional `base_url`).
    Gemini,
    /// Hosted Decisions API (`llm/decisions.rs`; serves `gate` slot only, requires `base_url`).
    Decisions,
    #[cfg(any(test, feature = "test-mock"))]
    Mock,
}

/// Supported operator-configurable kinds in error display order (`mock` omitted).
pub const SUPPORTED_BACKEND_KINDS: &[&str] = &["anthropic", "deepseek", "openai", "openai-chat", "openai-responses", "chatgpt", "alibaba", "council", "gemini", "decisions"];

impl BackendKind {
    /// Whether generation requests carry the slot's output limit.
    pub fn sends_output_limit(self) -> bool {
        !matches!(self, Self::ChatGpt | Self::Decisions)
    }

    /// Whether a copied slot must name a limit. Council slots may serve
    /// the gate without making a generation request.
    pub(crate) fn requires_slot_output_limit(self) -> bool {
        self != Self::Council && self.sends_output_limit()
    }

    /// Whether a backend of this kind can run a chat turn. A `decisions`
    /// backend only answers decisions, so a context's `model`, `distill`
    /// or `image` slot may not name it.
    pub fn runs_chat_turns(self) -> bool {
        self != Self::Decisions
    }

    /// The canonical lowercase token — what lands in the `kind` column.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::DeepSeek => "deepseek",
            Self::Alibaba => "alibaba",
            Self::OpenAi => "openai",
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::ChatGpt => "chatgpt",
            Self::Council => "council",
            Self::Gemini => "gemini",
            Self::Decisions => "decisions",
            #[cfg(any(test, feature = "test-mock"))]
            Self::Mock => "mock",
        }
    }

    /// Parse a `kind` token, returning an error listing supported kinds on unknown input.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "anthropic" => Ok(Self::Anthropic),
            "deepseek" => Ok(Self::DeepSeek),
            "alibaba" => Ok(Self::Alibaba),
            "openai" => Ok(Self::OpenAi),
            "openai-chat" => Ok(Self::OpenAiChat),
            "openai-responses" => Ok(Self::OpenAiResponses),
            "chatgpt" => Ok(Self::ChatGpt),
            "council" => Ok(Self::Council),
            "gemini" => Ok(Self::Gemini),
            "decisions" => Ok(Self::Decisions),
            #[cfg(any(test, feature = "test-mock"))]
            "mock" => Ok(Self::Mock),
            other => Err(unknown_backend_kind_message(other)),
        }
    }

    /// Default env var for this kind at `base_url` (`OPENAI_API_KEY` only for api.openai.com).
    pub fn standard_env_var(&self, base_url: Option<&str>) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::DeepSeek => Some("DEEPSEEK_API_KEY"),
            Self::Alibaba => Some("ALIBABA_API_KEY"),
            Self::Gemini => Some("GEMINI_API_KEY"),
            Self::OpenAi | Self::OpenAiChat | Self::OpenAiResponses => base_url
                .is_some_and(crate::llm::openai::is_hosted_openai)
                .then_some("OPENAI_API_KEY"),
            Self::Decisions => base_url.and_then(crate::llm::decisions::Wire::hosted_key_env),
            Self::ChatGpt | Self::Council => None,
            #[cfg(any(test, feature = "test-mock"))]
            Self::Mock => None,
        }
    }

    /// Whether this kind requires an explicit `base_url`.
    pub fn requires_base_url(&self) -> bool {
        matches!(self, Self::OpenAi | Self::OpenAiChat | Self::OpenAiResponses | Self::Alibaba | Self::Council | Self::Decisions)
    }
}

pub fn unknown_backend_kind_message(name: &str) -> String {
    format!(
        "unknown backend kind '{name}' (supported: {})",
        SUPPORTED_BACKEND_KINDS.join(", ")
    )
}

/// Per-model metadata for one backend, keyed by model id.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ModelInfo {
    /// Total context window in tokens (`None` when unconfigured; never defaulted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,

    /// Opaque provider-specific JSON metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<String>,

    /// Default tunables copied into slots that leave a parameter unset.
    #[serde(default)]
    pub tunables: SlotTunables,
}

/// Configured LLM endpoint resolved from `backends` and `backend_models`.
#[derive(Debug, Clone, PartialEq)]
pub struct BackendConfig {
    /// Unique registry handle (`--model <name>/<model>`).
    pub name: String,
    pub kind: BackendKind,
    /// Endpoint URL. Required where [`BackendKind::requires_base_url`] says so,
    /// an override for Anthropic, DeepSeek and Gemini, unused by ChatGpt.
    pub base_url: Option<String>,
    /// Env-var name holding the API key.
    pub api_key_env: Option<String>,
    /// Key file path (`~` expanded, trimmed contents).
    pub api_key_file: Option<String>,
    /// Allow registration without a resolved key for network-auth gateways.
    pub key_optional: bool,
    /// Per-request HTTP and total stream timeout (`None` uses `TimeoutPolicy::llm_request_timeout`).
    pub request_timeout_secs: Option<u64>,
    /// Per-chunk idle timeout (`None` uses `TimeoutPolicy::llm_idle_timeout`).
    pub idle_timeout_secs: Option<u64>,
    /// Max concurrent requests at this endpoint's origin (`None` = unlimited). See `llm::endpoint`.
    pub max_concurrent: Option<u32>,
    /// Per-model metadata keyed by model id.
    pub models: HashMap<String, ModelInfo>,
}

impl BackendConfig {
    pub fn new(name: impl Into<String>, kind: BackendKind) -> Self {
        Self {
            name: name.into(),
            kind,
            base_url: None,
            api_key_env: None,
            api_key_file: None,
            key_optional: false,
            request_timeout_secs: None,
            idle_timeout_secs: None,
            max_concurrent: None,
            models: HashMap::new(),
        }
    }

    pub fn with_api_key_env(mut self, env_var: impl Into<String>) -> Self {
        self.api_key_env = Some(env_var.into());
        self
    }

    pub fn with_api_key_file(mut self, path: impl Into<String>) -> Self {
        self.api_key_file = Some(path.into());
        self
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    pub fn with_key_optional(mut self, key_optional: bool) -> Self {
        self.key_optional = key_optional;
        self
    }

    /// Configured context window for `model` (`None` when unset).
    pub fn context_window(&self, model: &str) -> Option<u64> {
        self.models.get(model)?.context_window
    }

    pub fn model_tunables(&self, model: &str) -> Option<&SlotTunables> {
        self.models.get(model).map(|m| &m.tunables)
    }

    /// Resolve API key: `api_key_file` first (warns and falls through if unreadable),
    /// then explicit `api_key_env` or the kind's `standard_env_var`.
    pub fn resolve_api_key(&self) -> Option<String> {
        if let Some(path) = &self.api_key_file {
            match read_secret_file(path) {
                Ok(key) => return Some(key),
                Err(e) => tracing::warn!(
                    backend = %self.name,
                    path = %path,
                    error = %e,
                    "api_key_file configured but unreadable; falling through to env"
                ),
            }
        }

        // An explicit-but-unset env var does not fall back to the kind's standard var.
        let env_var = match &self.api_key_env {
            Some(name) => name.as_str(),
            None => self.kind.standard_env_var(self.base_url.as_deref())?,
        };
        std::env::var(env_var).ok()
    }

    /// Whether a decisions endpoint may be plain http to a remote host: only
    /// a keyless gateway (`key_optional` with no key source named), so a key
    /// never crosses cleartext.
    pub fn allows_plain_http(&self) -> bool {
        self.key_optional && self.api_key_env.is_none() && self.api_key_file.is_none()
    }

    /// Write-time structural validation.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("backend name must not be empty".to_string());
        }
        if self.name.contains('/') {
            return Err(format!(
                "backend name '{}' must not contain '/': a model is written <backend>/<model>, \
                 split at the first '/'",
                self.name
            ));
        }
        if self.kind == BackendKind::Decisions {
            crate::llm::decisions::Wire::for_url_with_plain_http(self.base_url.as_deref().unwrap_or(""), self.allows_plain_http())
                .map_err(|e| format!("backend '{}' has kind 'decisions': {e}", self.name))?;
        }
        if self.kind.requires_base_url() && self.base_url.as_deref().unwrap_or("").trim().is_empty()
        {
            return Err(format!(
                "backend '{}' has kind '{}', which needs --base-url \
                 (e.g. https://api.openai.com/v1 or http://localhost:11434/v1) — \
                 the kind says which protocol, the URL says which endpoint",
                self.name,
                self.kind.as_str(),
            ));
        }
        if matches!(self.kind, BackendKind::OpenAi | BackendKind::OpenAiChat | BackendKind::OpenAiResponses) {
            let url = reqwest::Url::parse(self.base_url.as_deref().unwrap_or_default())
                .map_err(|e| format!("invalid --base-url: {e}"))?;
            let loopback = match url.host() {
                Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
                return Err("OpenAI --base-url must omit credentials, query and fragment".into());
            }
            // Generic local servers have always allowed an omitted key.
            let keyless = (self.kind == BackendKind::OpenAi || self.key_optional)
                && self.api_key_env.is_none() && self.api_key_file.is_none()
                && self.kind.standard_env_var(Some(url.as_str())).is_none();
            if !(url.scheme() == "https" || url.scheme() == "http" && (loopback || keyless)) {
                return Err("use HTTPS or a keyless HTTP gateway with --key-optional and no key source".into());
            }
        }
        if self.kind == BackendKind::ChatGpt {
            if self.base_url.is_some() {
                return Err(format!(
                    "backend '{}' has kind 'chatgpt', which takes no --base-url: \
                     its signed-in tokens go only to api.openai.com",
                    self.name
                ));
            }
            if self.api_key_env.is_some() || self.api_key_file.is_some() {
                return Err(format!(
                    "backend '{}' has kind 'chatgpt', which takes no API key: \
                     sign it in with `kj backend login '{}'`",
                    self.name, self.name
                ));
            }
            crate::llm::chatgpt::credentials::check_backend_name(&self.name)
                .map_err(|e| format!("backend '{}': {e}", self.name))?;
        }

        if let Some(secs) = self.request_timeout_secs
            && secs == 0
        {
            return Err(format!(
                "backend '{}': --request-timeout must be a positive number of seconds",
                self.name
            ));
        }
        if let Some(secs) = self.idle_timeout_secs
            && secs == 0
        {
            return Err(format!(
                "backend '{}': --idle-timeout must be a positive number of seconds",
                self.name
            ));
        }
        if self.max_concurrent == Some(0) {
            return Err(format!(
                "backend '{}': --max-concurrent must be at least 1; omit it for no limit",
                self.name
            ));
        }
        if self.base_url.is_some() {
            crate::llm::endpoint::endpoint_key(&self.name, self.base_url.as_deref())
                .map_err(|e| format!("backend '{}': --base-url {e}", self.name))?;
        }
        Ok(())
    }
}

/// A model alias maps a short name to a specific backend + model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelAlias {
    /// Backend name (registry key).
    pub backend: String,
    pub model: String,
}

/// Request parameters for a model/character/binding slot (`None` = omitted on wire).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SlotTunables {
    /// Maximum RESPONSE tokens. Not the context window — a different number.
    pub max_tokens: Option<u64>,
    /// Hosted tools the provider runs inside the reply; a context's `model`
    /// slot alone carries any (docs/hosted-tools.md).
    #[serde(default)]
    pub hosted: Vec<super::stream::HostedToolSpec>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    /// Provider effort ladder token (`low`…`max` on the Claude 5 family).
    pub effort: Option<String>,
    pub thinking_budget: Option<u64>,
    pub thinking_style: Option<String>,
    /// Answer length (`low`|`medium`|`high`), sent by the ChatGPT plan route.
    pub verbosity: Option<String>,
    /// Reasoning summary (`none`|`auto`|`concise`|`detailed`), sent by the
    /// ChatGPT plan route.
    pub reasoning_summary: Option<String>,
    /// Assistant `phase` on the Responses API: unset replays the ones the
    /// server recorded, `on` also derives missing ones, `off` sends none.
    pub replay_phase: Option<String>,
    /// VFS path of a decision program. A model slot's turns on a council
    /// backend are then assembled from council decisions.
    pub decide: Option<String>,
}

/// Configuration for the embedding service (`embedding_config` singleton):
/// an `openai` kind backend, which owns the base URL and the key, plus the
/// model, vector size and prompt profile to ask it for.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingModelConfig {
    pub enabled: bool,
    pub backend: BackendConfig,
    pub model: String,
    pub dimensions: usize,
    pub profile: kaijutsu_index::EmbeddingProfile,
    pub timeout_ms: u64,
    pub max_in_flight: usize,
    /// UTF-8 byte budget of the context projection used by semantic search.
    pub max_context_bytes: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_window_resolves_configured_value() {
        let mut config = BackendConfig::new("anthropic", BackendKind::Anthropic);
        config.models.insert(
            "claude-opus-4-8".to_string(),
            ModelInfo {
                context_window: Some(1_000_000),
                extra: None,
                tunables: Default::default(),
            },
        );
        assert_eq!(config.context_window("claude-opus-4-8"), Some(1_000_000));
    }

    #[test]
    fn context_window_is_none_for_an_unlisted_model() {
        let config = BackendConfig::new("anthropic", BackendKind::Anthropic);
        assert_eq!(config.context_window("claude-opus-4-8"), None);
    }

    #[test]
    fn context_window_is_none_when_entry_present_but_unset() {
        let mut config = BackendConfig::new("anthropic", BackendKind::Anthropic);
        config
            .models
            .insert("claude-sonnet-4-20250514".to_string(), ModelInfo::default());
        assert_eq!(config.context_window("claude-sonnet-4-20250514"), None);
    }

    #[test]
    fn kind_parse_round_trips_and_rejects_unknown() {
        for k in SUPPORTED_BACKEND_KINDS {
            let parsed = BackendKind::parse(k).expect("supported kind parses");
            assert_eq!(parsed.as_str(), *k);
        }
        let err = BackendKind::parse("bogus-kind").unwrap_err();
        assert!(err.contains("unknown backend kind 'bogus-kind'"), "{err}");
        assert!(err.contains("anthropic"), "error names the closed set: {err}");
        assert_eq!(BackendKind::parse("gemini"), Ok(BackendKind::Gemini));
        assert_eq!(BackendKind::Gemini.standard_env_var(None), Some("GEMINI_API_KEY"));
        assert!(!BackendKind::Gemini.requires_base_url());
    }

    #[test]
    fn openai_kind_requires_a_base_url() {
        // "openai" means "some OpenAI-compatible server" — without a URL the
        // row does not say which one, so the write must fail loud.
        let bare = BackendConfig::new("gpt", BackendKind::OpenAi);
        let err = bare.validate().unwrap_err();
        assert!(err.contains("--base-url"), "{err}");

        let with_url = bare.clone().with_base_url("https://api.openai.com/v1");
        assert!(with_url.validate().is_ok());

        // The other kinds have real endpoints of their own.
        assert!(BackendConfig::new("anthropic", BackendKind::Anthropic).validate().is_ok());
        assert!(BackendConfig::new("deepseek", BackendKind::DeepSeek).validate().is_ok());
    }

    #[test]
    fn chatgpt_kind_signs_in_and_names_no_endpoint() {
        assert_eq!(BackendKind::parse("chatgpt"), Ok(BackendKind::ChatGpt));
        assert!(SUPPORTED_BACKEND_KINDS.contains(&"chatgpt"));
        assert_eq!(BackendKind::ChatGpt.standard_env_var(Some("https://api.openai.com/v1")), None);
        let plain = BackendConfig::new("gpt-plan", BackendKind::ChatGpt);
        assert!(plain.validate().is_ok());
        for (bad, needle) in [
            (plain.clone().with_base_url("https://api.openai.com/v1"), "--base-url"),
            (plain.clone().with_api_key_env("OPENAI_API_KEY"), "key"),
            (plain.clone().with_api_key_file("/k"), "key"),
            (BackendConfig::new("gpt plan", BackendKind::ChatGpt), "letters"),
        ] {
            let err = bad.validate().unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
    }

    #[test]
    fn decisions_kind_names_its_endpoint_and_reads_that_apis_key() {
        use crate::llm::decisions::{GEMINI_DECISIONS_URL, OPENROUTER_DECISIONS_URL};
        assert_eq!(BackendKind::parse("decisions"), Ok(BackendKind::Decisions));
        assert!(SUPPORTED_BACKEND_KINDS.contains(&"decisions"));
        let bare = BackendConfig::new("jev", BackendKind::Decisions);
        assert!(bare.validate().unwrap_err().contains("--base-url"));
        let chat = bare.clone().with_base_url("https://openrouter.ai/api/v1");
        let err = chat.validate().unwrap_err();
        assert!(err.contains(OPENROUTER_DECISIONS_URL) && err.contains("'jev'"), "{err}");
        assert!(bare.clone().with_base_url(OPENROUTER_DECISIONS_URL).validate().is_ok());
        assert!(bare.clone().with_base_url(GEMINI_DECISIONS_URL).validate().is_ok());
        let kind = BackendKind::Decisions;
        assert_eq!(kind.standard_env_var(Some(OPENROUTER_DECISIONS_URL)), Some("OPENROUTER_API_KEY"));
        assert_eq!(kind.standard_env_var(Some(GEMINI_DECISIONS_URL)), Some("GEMINI_API_KEY"));
        assert_eq!(kind.standard_env_var(Some("https://openrouter.ai/api/v1")), None);
        assert_eq!(kind.standard_env_var(Some("https://proxy.test/api/alpha/decisions")), None, "a proxy names its own key");
        assert_eq!(kind.standard_env_var(Some("https://openrouter.ai/v1beta/decisions")), None, "no Gemini key to openrouter.ai");
        assert!(!kind.sends_output_limit());
        assert!(!kind.requires_slot_output_limit());
        assert!(!kind.runs_chat_turns());
        assert!(BackendKind::Council.runs_chat_turns());
    }

    #[test]
    fn decisions_kind_speaks_openai_and_reads_openai_api_key() {
        use crate::llm::decisions::OPENAI_DECISIONS_URL;
        let kind = BackendKind::Decisions;
        let bare = BackendConfig::new("oa", BackendKind::Decisions);
        assert!(bare.clone().with_base_url(OPENAI_DECISIONS_URL).validate().is_ok());
        assert_eq!(kind.standard_env_var(Some(OPENAI_DECISIONS_URL)), Some("OPENAI_API_KEY"));
        assert_eq!(kind.standard_env_var(Some("https://proxy.test/v1/decisions")), None, "a proxy names its own key");
        assert_eq!(kind.standard_env_var(Some("http://gateway.test/v1/decisions")), None);
        let err = bare.with_base_url("https://api.openai.com/v1").validate().unwrap_err();
        assert!(err.contains(OPENAI_DECISIONS_URL), "{err}");
    }

    /// A remote plain-http decisions endpoint validates only for a keyless
    /// gateway: `key_optional` with neither `api_key_env` nor `api_key_file`.
    ///
    /// Falsified by a remote http URL that validates without `key_optional`,
    /// or beside a named key source.
    #[test]
    fn remote_plain_http_validates_only_for_a_keyless_backend() {
        let gateway = "http://gateway.test/v1/decisions";
        let bare = BackendConfig::new("oa", BackendKind::Decisions).with_base_url(gateway);
        assert!(!bare.allows_plain_http());
        let err = bare.validate().unwrap_err();
        assert!(err.contains("http") && err.contains("--key-optional"), "{err}");

        let keyless = bare.clone().with_key_optional(true);
        assert!(keyless.allows_plain_http());
        assert!(keyless.validate().is_ok());

        for keyed in [
            keyless.clone().with_api_key_env("OPENAI_API_KEY"),
            keyless.clone().with_api_key_file("/k"),
            bare.clone().with_api_key_env("OPENAI_API_KEY"),
            bare.clone().with_api_key_file("/k"),
        ] {
            assert!(!keyed.allows_plain_http());
            let err = keyed.validate().unwrap_err();
            assert!(err.contains("http"), "{err}");
        }
        // Loopback http stays valid for any backend.
        let loopback = BackendConfig::new("oa", BackendKind::Decisions)
            .with_base_url("http://127.0.0.1:9/v1/decisions")
            .with_api_key_env("K");
        assert!(loopback.validate().is_ok());
    }

    #[test]
    fn alibaba_kind_needs_a_base_url_and_reads_its_own_key() {
        assert_eq!(BackendKind::parse("alibaba"), Ok(BackendKind::Alibaba));
        assert!(SUPPORTED_BACKEND_KINDS.contains(&"alibaba"));
        let bare = BackendConfig::new("alibaba-token", BackendKind::Alibaba);
        let err = bare.validate().unwrap_err();
        assert!(err.contains("--base-url"), "{err}");
        let plan = "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1";
        assert!(bare.with_base_url(plan).validate().is_ok());
        for url in [Some(plan), Some("https://api.openai.com/v1"), None] {
            assert_eq!(BackendKind::Alibaba.standard_env_var(url), Some("ALIBABA_API_KEY"), "{url:?}");
        }
    }

    #[test]
    fn env_var_resolution_uses_explicit_name() {
        // SAFETY: single-threaded test; unique var name avoids cross-test races.
        unsafe {
            std::env::set_var("KAIJUTSU_TEST_EXPLICIT_ENV", "test-key-from-env");
        }
        let config = BackendConfig::new("t", BackendKind::Anthropic)
            .with_api_key_env("KAIJUTSU_TEST_EXPLICIT_ENV");
        assert_eq!(config.resolve_api_key(), Some("test-key-from-env".into()));
        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("KAIJUTSU_TEST_EXPLICIT_ENV");
        }
    }

    #[test]
    fn kind_standard_env_var_is_the_fallback() {
        // SAFETY: single-threaded test.
        unsafe {
            std::env::set_var("DEEPSEEK_API_KEY", "sk-standard");
        }
        // No api_key_env, no api_key_file — the kind's own var answers.
        let config = BackendConfig::new("deepseek", BackendKind::DeepSeek);
        assert_eq!(config.resolve_api_key().as_deref(), Some("sk-standard"));
        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("DEEPSEEK_API_KEY");
        }
    }

    #[test]
    fn openai_kind_reads_the_openai_key_only_for_api_openai_com() {
        let kind = BackendKind::OpenAi;
        assert_eq!(kind.standard_env_var(Some("https://api.openai.com/v1")), Some("OPENAI_API_KEY"));
        for url in [
            "http://localhost:11434/v1",
            "https://openrouter.ai/api/v1",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "https://api.openai.com.example/v1",
        ] {
            assert_eq!(kind.standard_env_var(Some(url)), None, "{url}");
        }
        assert_eq!(kind.standard_env_var(None), None);
        // The other kinds name their own provider's key wherever they point.
        assert_eq!(BackendKind::DeepSeek.standard_env_var(Some("https://proxy.example")), Some("DEEPSEEK_API_KEY"));
        assert_eq!(BackendKind::Anthropic.standard_env_var(Some("https://gateway.example")), Some("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn key_file_is_read_and_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deepseek-key");
        // Trailing newline + surrounding whitespace must be stripped.
        std::fs::write(&path, "  sk-from-file\n").unwrap();

        let config = BackendConfig::new("deepseek", BackendKind::DeepSeek)
            .with_api_key_file(path.to_str().unwrap());
        assert_eq!(config.resolve_api_key().as_deref(), Some("sk-from-file"));
    }

    #[test]
    fn key_file_beats_env() {
        // SAFETY: single-threaded test; unique var name avoids cross-test races.
        unsafe {
            std::env::set_var("KEYFILE_PRECEDENCE_ENV", "sk-from-env");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "sk-from-file").unwrap();

        let config = BackendConfig::new("deepseek", BackendKind::DeepSeek)
            .with_api_key_env("KEYFILE_PRECEDENCE_ENV")
            .with_api_key_file(path.to_str().unwrap());
        assert_eq!(config.resolve_api_key().as_deref(), Some("sk-from-file"));

        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("KEYFILE_PRECEDENCE_ENV");
        }
    }

    #[test]
    fn unreadable_key_file_falls_through_to_env() {
        // SAFETY: single-threaded test; unique var name.
        unsafe {
            std::env::set_var("MISSING_FILE_FALLBACK_ENV", "sk-from-env");
        }
        let config = BackendConfig::new("deepseek", BackendKind::DeepSeek)
            .with_api_key_env("MISSING_FILE_FALLBACK_ENV")
            .with_api_key_file("/nonexistent/path/to/key");
        // A configured-but-missing file must not silently yield "no key";
        // it warns (see resolve_api_key) and falls through to the env var.
        assert_eq!(config.resolve_api_key().as_deref(), Some("sk-from-env"));

        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("MISSING_FILE_FALLBACK_ENV");
        }
    }

    #[test]
    fn empty_key_file_is_not_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blank-key");
        std::fs::write(&path, "   \n\n").unwrap();

        // The helper rejects a whitespace-only file outright...
        assert!(read_secret_file(path.to_str().unwrap()).is_err());

        // ...and resolve_api_key falls through to an (unset) explicit env var,
        // yielding None rather than a blank key.
        let config = BackendConfig::new("deepseek", BackendKind::DeepSeek)
            .with_api_key_file(path.to_str().unwrap())
            .with_api_key_env("DEFINITELY_UNSET_KEY_VAR_XYZ");
        assert_eq!(config.resolve_api_key(), None);
    }
}
