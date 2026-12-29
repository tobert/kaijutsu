//! `kj backend` — the SQL-native LLM backend surface.
//!
//! A **backend** is one configured endpoint: a free-form unique `name` (the
//! handle you type) plus a closed `kind` (`anthropic` | `deepseek` | `openai` |
//! `chatgpt` | `alibaba` | `council` | `gemini` | `decisions`) that picks which client speaks for it. That split is the point of this
//! renovation — the demolished `models.toml` made the `[providers.<name>]`
//! table name BE the provider type, so two Anthropic gateways were
//! inexpressible and a local server had to be called `ollama`/`lemonade`/
//! `local` because those strings were hardcoded provider types.
//!
//! Rows live in `kernel_db` (`backends`, `backend_models`).
//! There is no TOML in this path and no host file to edit. **No key material
//! is ever stored** — only an env-var NAME (`--api-key-env`) or a file path
//! (`--api-key-file`). A `chatgpt` backend has no key: `kj backend login`
//! signs it in, and its tokens live in the kernel's credentials directory.
//!
//! Every mutation ends with [`KjDispatcher::reload_llm_registry`], so a
//! backend change takes effect on the next turn with no kernel restart.

use clap::{Parser, Subcommand};
use kaijutsu_types::BackendId;

use crate::kernel_db::{BackendModelRow, BackendRow, KernelDb};
use crate::llm::BackendKind;

use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "backend",
    about = "LLM backends: one row per endpoint (name + kind).",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct BackendArgs {
    #[command(subcommand)]
    command: BackendCommand,
}

#[derive(Subcommand, Debug)]
enum BackendCommand {
    /// List configured backends.
    #[command(alias = "ls")]
    List,
    /// Show one backend: its key source, its endpoint's limit, in-flight
    /// count, and cooldown, and its models.
    Show {
        /// Backend name
        name: String,
    },
    /// Create or update a backend (upsert on `name`).
    ///
    /// This declares the WHOLE row: every field you omit is cleared, so a
    /// half-applied config can't happen behind your back. Re-state the flags
    /// you want to keep.
    Set {
        /// Backend name — free-form, unique (e.g. anthropic, gpt, nagaya)
        name: String,
        /// Wire dialect. Use openai for compatible Chat Completions servers,
        /// openai-chat for OpenAI Chat Completions rules at a gateway, or
        /// openai-responses for Responses over HTTP. The latter two require
        /// a key or --key-optional. A remote HTTP gateway must be keyless.
        /// Other kinds include anthropic and deepseek.
        /// chatgpt is OpenAI's Responses API on a ChatGPT Plus or Pro plan; it
        /// takes no key and no --base-url, and `kj backend login` signs it in.
        /// alibaba is Alibaba Model Studio; its key defaults to
        /// ALIBABA_API_KEY. council is a nagaya (/v1/nagaya) server,
        /// which serves chat turns, gate decisions and embeddings. gemini is
        /// Google's native Gemini API; its key defaults to GEMINI_API_KEY.
        /// decisions is a Decisions API (OpenRouter, Gemini, or OpenAI), which
        /// answers gate decisions with probabilities and runs no chat turn;
        /// bind a guardian character on it with
        /// `kj character set '<name>' --guardian '<guardian>'`.
        #[arg(long)]
        kind: String,
        /// Endpoint URL. REQUIRED for openai, openai-chat and openai-responses (it says WHICH
        /// OpenAI-compatible server) and for alibaba (the Token Plan,
        /// https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1,
        /// or a workspace endpoint); optional gateway override for anthropic;
        /// unnecessary for deepseek; required for council (the server
        /// address, such as http://nagaya.example.ts.net:8091) and for decisions, as
        /// the full endpoint, https://openrouter.ai/api/alpha/decisions or
        /// /api/v1/decisions (key defaults to OPENROUTER_API_KEY),
        /// https://generativelanguage.googleapis.com/v1beta/decisions (key
        /// defaults to GEMINI_API_KEY), or https://api.openai.com/v1/decisions
        /// (key defaults to OPENAI_API_KEY). A decisions gateway on a
        /// tailnet may be plain http, such as
        /// http://gateway.example.ts.net/v1/decisions, with --key-optional and
        /// no --api-key-env or --api-key-file; a keyed backend needs https
        /// (http on localhost is fine).
        #[arg(long = "base-url")]
        base_url: Option<String>,
        /// Environment variable NAME holding the API key (never the key)
        #[arg(long = "api-key-env")]
        api_key_env: Option<String>,
        /// Path to a file whose trimmed contents are the API key (~ expanded).
        /// Tried before the env var.
        #[arg(long = "api-key-file")]
        api_key_file: Option<String>,
        /// Allow a gateway that authenticates by network identity.
        /// A keyless openai-chat, openai-responses or decisions backend
        /// sends no auth header. Omit both key sources for keyless use.
        #[arg(long = "key-optional")]
        key_optional: bool,
        /// Total seconds one call may take, HTTP and stream alike. Unset
        /// takes the kernel default (300).
        #[arg(long = "request-timeout")]
        request_timeout: Option<u64>,
        /// Seconds a stream may deliver nothing before the kernel gives up
        /// on it. Unset takes the kernel default (120). Raise it for a local
        /// box whose prefill takes minutes.
        #[arg(long = "idle-timeout")]
        idle_timeout: Option<u64>,
        /// The most requests in flight at this backend's endpoint (scheme,
        /// host, and port of --base-url; a backend with no --base-url is its
        /// own endpoint). A request past the limit waits for a slot until its
        /// own deadline. Backends at one endpoint use the smallest limit.
        /// Unset is unlimited.
        #[arg(long = "max-concurrent")]
        max_concurrent: Option<u32>,
    },
    /// Sign a chatgpt backend in to a ChatGPT plan.
    ///
    /// Without --callback, prints an address to open in any browser. After
    /// you approve, the browser goes to http://127.0.0.1:1455/auth/callback,
    /// which fails to load; that is expected. Copy that whole address and run
    /// this again with --callback '<address>' within 15 minutes; the waiting
    /// sign-in is held in memory, so a kernel restart between the two calls
    /// needs a fresh start. Plan usage needs a ChatGPT Plus or Pro
    /// subscription.
    Login {
        /// Backend name (kind chatgpt)
        name: String,
        /// The address the browser ended on after you approved
        #[arg(long)]
        callback: Option<String>,
    },
    /// Remove a chatgpt backend's sign-in. The backend row stays.
    Logout {
        /// Backend name
        name: String,
    },
    /// Ask a decisions backend one choice, yes/no, or score question, and
    /// print its probabilities.
    ///
    /// kj backend decide jev typesafe/jev-1.13 --state 'cmd: git push --force'
    /// --question 'Run this without asking a person?' --option 'allow=routine
    /// and easy to undo' --option 'ask=a person should see it first'
    ///
    /// The provider is paid for each call.
    Decide {
        /// Backend name (kind decisions)
        name: String,
        /// The model, such as typesafe/jev-1.13 (OpenRouter), gemini-decision-2
        /// (Gemini), or gpt-6-luna (OpenAI)
        model: String,
        /// The state the question is about, sent as text
        #[arg(long)]
        state: String,
        /// The question, as the model reads it
        #[arg(long)]
        question: String,
        /// One option, as LABEL=MEANING; repeat it for 2 to 255 options
        #[arg(long = "option", value_name = "LABEL=MEANING")]
        options: Vec<String>,
        /// Ask a yes/no question (`noul`, OpenAI's `predicate`) instead of a
        /// choice
        #[arg(long)]
        noul: bool,
        /// Optional description of what true (yes) means for --noul
        #[arg(long)]
        true_criteria: Option<String>,
        /// Optional description of what false (no) means for --noul
        #[arg(long)]
        false_criteria: Option<String>,
        /// One ordered rubric level for a score question; repeat, lowest first,
        /// for 2 to 255 levels (at most 10 on OpenAI and Jev)
        #[arg(long = "level", value_name = "TEXT")]
        levels: Vec<String>,
        /// Optional media URI (HTTPS or Files API) to attach as a
        /// multimodal content block alongside --state (Gemini only)
        #[arg(long)]
        media_uri: Option<String>,
        /// MIME type for --media-uri (e.g. audio/wav, image/png)
        #[arg(long)]
        media_type: Option<String>,
        /// Seconds to wait for the answer, capped by the backend's
        /// --request-timeout
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// Remove a backend. Refused while a character slot, a context's slot, an
    /// alias, or the embedding model (`kj embedding`) still names it.
    #[command(alias = "rm")]
    Remove {
        /// Backend name
        name: String,
    },
    /// Per-model metadata (context windows and sparse JSON extras).
    #[command(subcommand)]
    Model(BackendModelCommand),
}

#[derive(Subcommand, Debug)]
enum BackendModelCommand {
    /// Pin one model's metadata and tunables on a backend. Only the flags you
    /// pass change. A character slot's own value wins; a tunable the slot leaves
    /// unset is read from here when a context's slots are
    /// written, so a change reaches contexts after `kj context rotate`.
    ///
    /// kj backend model set ollama embeddinggemma-2:270m-q8_0-text --embedding-profile embeddinggemma
    Set {
        /// Backend name
        backend: String,
        /// Model id as the provider spells it
        model: String,
        /// Total context window (input + output) in tokens. Omit when
        /// unknown — an honest "unknown" beats a fabricated denominator.
        #[arg(long = "context-window")]
        context_window: Option<u64>,
        /// Sparse provider-specific JSON
        #[arg(long)]
        extra: Option<String>,
        #[command(flatten)]
        tunables: TunableFlags,
    },
    /// Drop one model's metadata row. Refused while it is the embedding
    /// model (`kj embedding`).
    #[command(alias = "rm")]
    Remove {
        /// Backend name
        backend: String,
        /// Model id
        model: String,
    },
}

/// The tunables and embedding profile a model row carries, as flags. Only the flags you pass
/// change; `--clear` unsets a field.
#[derive(clap::Args, Debug)]
struct TunableFlags {
    /// Maximum RESPONSE tokens, reasoning included (not the context window)
    #[arg(long = "max-tokens")]
    max_tokens: Option<u64>,
    /// Sampling temperature, 0.0..=2.0
    #[arg(long)]
    temperature: Option<f64>,
    /// Nucleus sampling, (0.0, 1.0]
    #[arg(long = "top-p")]
    top_p: Option<f64>,
    /// The provider's effort ladder token (e.g. low, high, max)
    #[arg(long)]
    effort: Option<String>,
    /// Extended-thinking token budget
    #[arg(long = "thinking-budget")]
    thinking_budget: Option<u64>,
    /// Extended-thinking style: budget needs --thinking-budget below max tokens
    #[arg(long = "thinking-style", value_parser = ["off", "auto", "adaptive", "budget"])]
    thinking_style: Option<String>,
    /// For an embedding model, the task prefixes the semantic index adds:
    /// embeddinggemma and qwen3 add their model's prompts, plain adds none.
    /// A council server's model takes plain. See `kj embedding`
    #[arg(long = "embedding-profile", value_parser = ["plain", "qwen3", "embeddinggemma"])]
    embedding_profile: Option<String>,
    /// Unset a field: max-tokens, temperature, top-p, effort,
    /// thinking-budget, thinking-style, or embedding-profile. Repeat for more
    #[arg(long = "clear", value_name = "FIELD")]
    clear: Vec<String>,
}

const TUNABLE_FIELDS: &str = "max-tokens, temperature, top-p, effort, thinking-budget, thinking-style, embedding-profile";

impl TunableFlags {
    /// Apply the given flags onto `row`: set what was passed, clear what
    /// `--clear` names. Refuses an unknown field, an empty token, and a field
    /// both set and cleared.
    fn apply(self, row: &mut BackendModelRow) -> Result<(), String> {
        for (name, value) in [("effort", &self.effort), ("thinking-style", &self.thinking_style)] {
            if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                return Err(format!("--{name} must not be empty; use --clear {name} to unset it"));
            }
        }
        let set = |field: &str| match field {
            "max-tokens" => self.max_tokens.is_some(),
            "temperature" => self.temperature.is_some(),
            "top-p" => self.top_p.is_some(),
            "effort" => self.effort.is_some(),
            "thinking-budget" => self.thinking_budget.is_some(),
            "thinking-style" => self.thinking_style.is_some(),
            "embedding-profile" => self.embedding_profile.is_some(),
            _ => false,
        };
        for field in &self.clear {
            if !TUNABLE_FIELDS.split(", ").any(|f| f == field) {
                return Err(format!("--clear {field}: not a field; choose from {TUNABLE_FIELDS}"));
            }
            if set(field) {
                return Err(format!("--{field} and --clear {field} together; pass one"));
            }
        }
        if self.embedding_profile.is_some() { row.embedding_profile = self.embedding_profile; }
        let t = &mut row.tunables;
        if let Some(v) = self.max_tokens { t.max_tokens = Some(v as i64); }
        if self.temperature.is_some() { t.temperature = self.temperature; }
        if self.top_p.is_some() { t.top_p = self.top_p; }
        if self.effort.is_some() { t.effort = self.effort; }
        if let Some(v) = self.thinking_budget { t.thinking_budget = Some(v as i64); }
        if self.thinking_style.is_some() { t.thinking_style = self.thinking_style; }
        for field in &self.clear {
            match field.as_str() {
                "max-tokens" => t.max_tokens = None,
                "temperature" => t.temperature = None,
                "top-p" => t.top_p = None,
                "effort" => t.effort = None,
                "thinking-budget" => t.thinking_budget = None,
                "thinking-style" => t.thinking_style = None,
                _ => row.embedding_profile = None,
            }
        }
        Ok(())
    }
}

impl BackendCommand {
    // Spell out every field so adding a new flag requires a catalog decision.
    fn catalog_update(&self) -> bool {
        let Self::Model(BackendModelCommand::Set {
            backend: _, model: _, context_window, extra: None,
            tunables: TunableFlags {
                max_tokens, effort, thinking_budget, thinking_style, clear,
                temperature: None, top_p: None, embedding_profile: None,
            },
        }) = self else { return false };
        (context_window.is_some() || max_tokens.is_some() || effort.is_some()
            || thinking_budget.is_some() || thinking_style.is_some() || !clear.is_empty())
            && clear.iter().all(|field| matches!(field.as_str(), "max-tokens" | "effort" | "thinking-budget" | "thinking-style"))
    }
}

/// Whether `catalog` may edit this model's row: it exists, and no guardian or
/// council judge uses the model.
fn catalog_target(db: &KernelDb, backend: &BackendRow, model: &str, exists: bool, judges: &[String]) -> Result<(), KjResult> {
    let name = &backend.name;
    if !exists {
        return Err(KjResult::Err(format!(
            "kj backend model set: catalog only updates existing model rows; {name}/{model} has none"
        )));
    }
    match db.judge_using_model(backend.backend_id, model, judges) {
        Ok(Some(judge)) => Err(KjResult::Err(format!(
            "kj backend model set: catalog cannot change {name}/{model}, used by guardian or council judge '{judge}'"
        ))),
        Ok(None) => Ok(()),
        Err(e) => Err(KjResult::Err(format!("kj backend model set: cannot check judging models: {e}"))),
    }
}

/// One model row for a person: its window, then each tunable it sets. An
/// unset tunable is not listed.
fn model_summary(m: &BackendModelRow) -> String {
    let mut parts = vec![m.context_window
        .map(|w| format!("{w} ctx"))
        .unwrap_or_else(|| "unknown ctx".to_string())];
    let t = &m.tunables;
    if let Some(v) = t.max_tokens { parts.push(format!("max_tokens={v}")); }
    if let Some(v) = &t.effort { parts.push(format!("effort={v}")); }
    if let Some(v) = t.temperature { parts.push(format!("temperature={v}")); }
    if let Some(v) = t.top_p { parts.push(format!("top_p={v}")); }
    if let Some(v) = t.thinking_budget { parts.push(format!("thinking_budget={v}")); }
    if let Some(v) = &t.thinking_style { parts.push(format!("thinking_style={v}")); }
    if let Some(v) = &m.embedding_profile { parts.push(format!("embedding_profile={v}")); }
    parts.join("  ")
}

/// How to configure a backend, for a kernel that has none. A kernel ships no
/// backends; README.md, "Quick Start" has more examples.
pub(crate) const NO_BACKEND_HINT: &str = "No LLM backend is configured: add one with \
     `kj backend set`, then give a character a model on it with `kj character model set`. For example, \
     `kj backend set deepseek --kind deepseek --api-key-env DEEPSEEK_API_KEY`, then \
     `kj character model set kohai deepseek/deepseek-flash --max-tokens 65536`.";

impl KjDispatcher {
    pub(crate) async fn dispatch_backend(
        &self,
        argv: &[String],
        caller: &KjCaller,
        catalog_bypass: bool,
    ) -> KjResult {
        let parsed = match super::parse_or_help::<BackendArgs>("backend", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        let mutating =
            !matches!(parsed.command, BackendCommand::List | BackendCommand::Show { .. } | BackendCommand::Decide { .. });
        // A sign-in changes no backend row, so it reloads nothing.
        let reloads = mutating
            && !matches!(parsed.command, BackendCommand::Login { .. } | BackendCommand::Logout { .. });
        let catalog_judges = match self
            .backend_access(&parsed.command, mutating, caller, catalog_bypass)
            .await
        {
            Ok(judges) => judges,
            Err(denied) => return denied,
        };

        // Set aside so the post-reload registration check below (the
        // clear-on-omit sharp edge fix) knows which backend name to look up
        // — the upsert can succeed while the registry still warn-skips it.
        let mut newly_set_backend: Option<String> = None;
        let mut result = match parsed.command {
            BackendCommand::List => self.backend_list(),
            BackendCommand::Show { name } => self.backend_show(&name),
            BackendCommand::Set {
                name,
                kind,
                base_url,
                api_key_env,
                api_key_file,
                key_optional,
                request_timeout,
                idle_timeout,
                max_concurrent,
            } => {
                newly_set_backend = Some(name.clone());
                self.backend_set(
                    &name,
                    &kind,
                    base_url,
                    api_key_env,
                    api_key_file,
                    key_optional,
                    request_timeout,
                    idle_timeout,
                    max_concurrent,
                    caller,
                ).await
            }
            BackendCommand::Login { name, callback } => self.backend_login(&name, callback.as_deref()).await,
            BackendCommand::Logout { name } => self.backend_logout(&name).await,
            BackendCommand::Decide {
                name,
                model,
                state,
                question,
                options,
                noul,
                true_criteria,
                false_criteria,
                levels,
                media_uri,
                media_type,
                timeout,
            } => {
                let origin = caller.inv.context_id.map(crate::llm::session::Origin::context);
                self.backend_decide(
                    &name,
                    &model,
                    state,
                    question,
                    &options,
                    noul,
                    true_criteria,
                    false_criteria,
                    &levels,
                    media_uri,
                    media_type,
                    timeout,
                    origin,
                )
                .await
            }
            BackendCommand::Remove { name } => self.backend_remove(&name).await,
            BackendCommand::Model(cmd) => self.backend_model(cmd, catalog_judges.as_deref()).await,
        };

        if reloads && matches!(result, KjResult::Ok { .. }) {
            // Live reload: the registry is a snapshot, so a write is only real
            // once it's swapped in. A failure here is loud — a silent one
            // would leave the operator's change invisible until a restart,
            // which is precisely the papercut this renovation removes.
            if let Err(e) = self.reload_llm_registry().await {
                return KjResult::Err(format!(
                    "kj backend: write landed but the LLM registry failed to reload: {e}"
                ));
            }
            // `backend set` is a declare-the-whole-row upsert (documented
            // policy — a partial update silently clears an omitted key
            // source). The write can therefore succeed while the registry
            // warn-skips the backend at build time (missing/invalid key,
            // say) — the row lands but nothing serves requests until fixed.
            // Say so here rather than leaving the operator to grep server
            // logs for a warning they don't know to look for.
            if let Some(name) = &newly_set_backend {
                let registered = self.kernel().llm().read().await.get(name).is_some();
                if let KjResult::Ok { message, .. } = &mut result {
                    let signed_out = registered
                        && self.kernel().llm().read().await.backend_config(name).is_some_and(|b| b.kind == BackendKind::ChatGpt)
                        && matches!(self.kernel().credentials().grant(name), Ok(None));
                    if signed_out {
                        message.push_str(&format!(
                            " — registered; sign it in with `kj backend login '{name}'` before its first turn"
                        ));
                    } else if registered {
                        message.push_str(" — registered and live");
                    } else {
                        message.push_str(
                            " — WARNING: not registered (check server logs); the row \
                             was written but the registry skipped it, most likely a \
                             missing or unresolvable API key. It will not serve \
                             requests until `kj backend set` is retried with a fix.",
                        );
                    }
                }
            }
        }
        result
    }

    /// Log a warning for each stored backend whose name holds a `/`. Such a
    /// name predates the refusal and can no longer be addressed as
    /// `<backend>/<model>`; the backend has to be recreated under a new name.
    /// Called at kernel start.
    pub fn warn_unaddressable_backends(&self) {
        let backends = match self.kernel_db().lock().list_backends() {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("could not list backends to check their names: {e}");
                return;
            }
        };
        for name in unaddressable_backend_names(backends.iter().map(|b| b.name.as_str())) {
            tracing::warn!(
                "backend '{name}' has a '/' in its name and cannot be addressed as <backend>/<model>; \
                 recreate it under a new name with `kj backend set`"
            );
        }
    }

    fn backend_list(&self) -> KjResult {
        let db = self.kernel_db().lock();
        let backends = match db.list_backends() {
            Ok(b) => b,
            Err(e) => return KjResult::Err(format!("kj backend list: {e}")),
        };
        // Iteration handles: a backend's NAME is its full, canonical handle
        // (UNIQUE, and what `--model <name>/<model>` takes), so no truncation.
        let names = serde_json::Value::Array(
            backends
                .iter()
                .map(|b| serde_json::Value::String(b.name.clone()))
                .collect(),
        );
        if backends.is_empty() {
            return KjResult::ok_with_data(
                NO_BACKEND_HINT.to_string(),
                names,
            );
        }
        let lines: Vec<String> = backends
            .iter()
            .map(|b| {
                let url = b.base_url.as_deref().unwrap_or("");
                format!("  {:<14} {:<10} {url}", b.name, b.kind)
            })
            .collect();
        KjResult::ok_with_data(lines.join("\n"), names)
    }

    /// The named backend, refused unless it is a `chatgpt` backend.
    fn chatgpt_backend(&self, verb: &str, name: &str) -> Result<(), String> {
        let row = self
            .kernel_db()
            .lock()
            .get_backend_by_name(name)
            .map_err(|e| format!("kj backend {verb}: {e}"))?
            .ok_or_else(|| format!("kj backend {verb}: '{name}' not found"))?;
        if row.kind != BackendKind::ChatGpt.as_str() {
            return Err(format!(
                "kj backend {verb}: '{name}' has kind '{}'; only a backend of kind 'chatgpt' signs in \
                 (`kj backend set '<name>' --kind chatgpt`)",
                row.kind
            ));
        }
        Ok(())
    }

    async fn backend_login(&self, name: &str, callback: Option<&str>) -> KjResult {
        if let Err(e) = self.chatgpt_backend("login", name) {
            return KjResult::Err(e);
        }
        let credentials = self.kernel().credentials();
        let Some(callback) = callback else {
            return match credentials.begin_sign_in(name) {
                Ok(url) => KjResult::ok(format!(
                    "Open this address in a browser and approve the sign-in:\n\n{url}\n\n\
                     The browser then goes to http://127.0.0.1:1455/auth/callback?... and fails to load; \
                     that is expected. Copy that whole address and run, within 15 minutes:\n\n  \
                     kj backend login '{name}' --callback '<address>'"
                )),
                Err(e) => KjResult::Err(format!("kj backend login: {e}")),
            };
        };
        match credentials.finish_sign_in(name, callback).await {
            Ok(grant) => KjResult::ok(format!(
                "{name} is signed in{}; requests now use the ChatGPT plan's usage",
                grant.account.map(|a| format!(" as {a}")).unwrap_or_default()
            )),
            Err(e) => KjResult::Err(format!("kj backend login: {e}")),
        }
    }

    async fn backend_logout(&self, name: &str) -> KjResult {
        if let Err(e) = self.chatgpt_backend("logout", name) {
            return KjResult::Err(e);
        }
        match self.kernel().credentials().remove(name).await {
            Ok(true) => KjResult::ok(format!("{name} is signed out")),
            Ok(false) => KjResult::ok(format!("{name} was not signed in")),
            Err(e) => KjResult::Err(format!("kj backend logout: {e}")),
        }
    }

    /// One typed question (`choice`, `noul`, or `score`) to a decisions
    /// backend, optionally attaching a multimodal media URI for Gemini.
    #[allow(clippy::too_many_arguments)]
    async fn backend_decide(
        &self,
        name: &str,
        model: &str,
        state: String,
        question: String,
        options: &[String],
        noul: bool,
        true_criteria: Option<String>,
        false_criteria: Option<String>,
        levels: &[String],
        media_uri: Option<String>,
        media_type: Option<String>,
        timeout: u64,
        origin: Option<crate::llm::session::Origin>,
    ) -> KjResult {
        use crate::llm::decisions::{Answer, ContentBlock, Input, MediaSource, Noul, Question, Score};
        let mode_count = usize::from(!options.is_empty()) + usize::from(noul) + usize::from(!levels.is_empty());
        if mode_count != 1 {
            return KjResult::Err(
                "kj backend decide: specify exactly one of --option (choice), --noul, or --level (score)".into(),
            );
        }
        let typed_q = if noul {
            let mut q = Noul::new(question);
            match (true_criteria, false_criteria) {
                (Some(t), Some(f)) => q = q.with_criteria(t, f),
                (None, None) => {}
                _ => {
                    return KjResult::Err(
                        "kj backend decide: pass both --true-criteria and --false-criteria together".into(),
                    );
                }
            }
            Question::Noul(q)
        } else if !levels.is_empty() {
            Question::Score(Score::new(question, levels.iter().cloned()))
        } else {
            let mut parsed = Vec::new();
            for option in options {
                match option.split_once('=') {
                    Some((label, meaning)) if !label.trim().is_empty() => parsed.push((label.trim(), meaning.trim())),
                    _ => {
                        return KjResult::Err(format!(
                            "kj backend decide: option {option:?} is not LABEL=MEANING, such as --option 'allow=routine'"
                        ));
                    }
                }
            }
            Question::Choice(crate::llm::decisions::Choice::new(question, parsed))
        };
        let input = match (media_uri, media_type) {
            (None, None) => Input::Text(state),
            (Some(uri), Some(mime_type)) => {
                let source = MediaSource::Uri { uri, mime_type: mime_type.clone() };
                let lower = mime_type.to_ascii_lowercase();
                let media_block = if lower.starts_with("image/") {
                    ContentBlock::Image { source, resolution: None }
                } else if lower.starts_with("audio/") {
                    ContentBlock::Audio { source }
                } else if lower.starts_with("video/") {
                    ContentBlock::Video { source, resolution: None }
                } else {
                    ContentBlock::Document { source }
                };
                Input::Blocks(vec![ContentBlock::Text { text: state }, media_block])
            }
            _ => {
                return KjResult::Err(
                    "kj backend decide: pass both --media-uri and --media-type together".into(),
                );
            }
        };
        let (provider, kind) = {
            let registry = self.kernel().llm().read().await;
            (registry.get(name), registry.backend_config(name).map(|b| b.kind.as_str()))
        };
        let Some(provider) = provider else {
            return KjResult::Err(format!(
                "kj backend decide: backend '{name}' is not registered (missing key? see `kj backend show '{name}'`)"
            ));
        };
        let Some(client) = provider.decisions() else {
            return KjResult::Err(format!(
                "kj backend decide: '{name}' has kind '{}'; only a backend of kind 'decisions' answers decisions",
                kind.unwrap_or("(unknown)")
            ));
        };
        let spend = crate::runtime::side_calls::SideCall::begin(
            self.kernel_db(), origin.map(|o| o.context), crate::runtime::side_calls::SideRole::Probe, name, model,
        );
        let decided = client
            .decide_kept(model, input, std::collections::BTreeMap::from([("q".to_string(), typed_q)]),
                std::time::Duration::from_secs(timeout), origin)
            .await;
        spend.decided(&decided);
        let response = match decided.result {
            Ok(response) => response,
            Err(e) => return KjResult::Err(format!("kj backend decide: {e}")),
        };
        let Some(answer) = response.answers.get("q") else {
            return KjResult::Err("kj backend decide: the checked reply has no answer for the question asked".into());
        };
        let usage = &response.usage;
        let cost = usage.cost.map(|c| format!(", ${c:.6}")).unwrap_or_default();
        let (mut lines, data) = match answer {
            Answer::Choice(a) => {
                let width = a.probabilities.keys().map(|l| l.chars().count()).max().unwrap_or(0);
                let mut ranked: Vec<(&String, &f64)> = a.probabilities.iter().collect();
                ranked.sort_by(|x, y| y.1.total_cmp(x.1).then(x.0.cmp(y.0)));
                let mut lines = vec![format!("choice: {}", a.choice)];
                lines.extend(ranked.iter().map(|(label, p)| format!("  {label:<width$} {p:.3}")));
                let data = serde_json::json!({
                    "model": response.model,
                    "type": "choice",
                    "choice": a.choice,
                    "probabilities": a.probabilities,
                    "confidence": a.confidence,
                    "usage": {"input_tokens": usage.input_tokens, "output_tokens": usage.output_tokens, "cost": usage.cost},
                });
                (lines, data)
            }
            Answer::Refused => {
                return KjResult::Err("kj backend decide: the model refused to answer this question".into());
            }
            Answer::Noul(a) => {
                let lines = vec![format!("noul: {:.3}", a.noul)];
                let data = serde_json::json!({
                    "model": response.model,
                    "type": "noul",
                    "noul": a.noul,
                    "confidence": a.confidence,
                    "usage": {"input_tokens": usage.input_tokens, "output_tokens": usage.output_tokens, "cost": usage.cost},
                });
                (lines, data)
            }
            Answer::Score(a) => {
                let mut lines = vec![format!("score: {:.3}", a.score)];
                for (label, p) in &a.probabilities {
                    let desc = a.legend.get(label).map(|d| format!(" ({d})")).unwrap_or_default();
                    lines.push(format!("  {label}: {p:.3}{desc}"));
                }
                let data = serde_json::json!({
                    "model": response.model,
                    "type": "score",
                    "score": a.score,
                    "probabilities": a.probabilities,
                    "legend": a.legend,
                    "confidence": a.confidence,
                    "usage": {"input_tokens": usage.input_tokens, "output_tokens": usage.output_tokens, "cost": usage.cost},
                });
                (lines, data)
            }
        };
        if let Some(confidence) = answer.confidence() {
            lines.push(format!("confidence: {confidence:.3}"));
        }
        lines.push(format!("model: {}", response.model));
        lines.push(format!("tokens: {} in, {} out{cost}", usage.input_tokens, usage.output_tokens));
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    fn backend_show(&self, name: &str) -> KjResult {
        let db = self.kernel_db().lock();
        let backend = match db.get_backend_by_name(name) {
            Ok(Some(b)) => b,
            Ok(None) => return KjResult::Err(format!("kj backend show: '{name}' not found")),
            Err(e) => return KjResult::Err(format!("kj backend show: {e}")),
        };
        let models = match db.list_backend_models(backend.backend_id) {
            Ok(m) => m,
            Err(e) => return KjResult::Err(format!("kj backend show: {e}")),
        };
        let mut lines = vec![
            format!("Backend: {}", backend.name),
            format!("Kind: {}", backend.kind),
        ];
        if let Some(u) = &backend.base_url {
            lines.push(format!("Base URL: {u}"));
            if backend.kind == BackendKind::Decisions.as_str() {
                let allow_plain_http =
                    backend.key_optional && backend.api_key_env.is_none() && backend.api_key_file.is_none();
                lines.push(match crate::llm::decisions::Wire::for_url_with_plain_http(u, allow_plain_http) {
                    Ok(wire) => format!("Speaks: {}", wire.label()),
                    Err(e) => format!("Speaks: nothing ({e})"),
                });
            }
        }
        // Key SOURCE, never the key. Report whether each declared source
        // currently resolves so a missing file/unset var is visible here
        // instead of at turn time.
        match &backend.api_key_file {
            Some(f) => lines.push(format!(
                "Key file: {f} ({})",
                if std::fs::read_to_string(shellexpand::tilde(f).as_ref())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                {
                    "readable"
                } else {
                    "UNREADABLE"
                }
            )),
            None => lines.push("Key file: (none)".to_string()),
        }
        let env_name = backend.api_key_env.clone().or_else(|| {
            BackendKind::parse(&backend.kind)
                .ok()
                .and_then(|k| k.standard_env_var(backend.base_url.as_deref()).map(str::to_string))
        });
        match &env_name {
            Some(v) => lines.push(format!(
                "Key env: {v} ({})",
                if std::env::var(v).is_ok() { "set" } else { "UNSET" }
            )),
            None => lines.push("Key env: (none)".to_string()),
        }
        lines.push(format!("Key optional: {}", backend.key_optional));
        if backend.kind == BackendKind::ChatGpt.as_str() {
            lines.push(match self.kernel().credentials().grant(&backend.name) {
                Ok(Some(grant)) => {
                    let left = grant.expires_at - crate::llm::chatgpt::credentials::now();
                    format!(
                        "Sign-in: {} (access token {}; refreshed as needed)",
                        grant.account.as_deref().unwrap_or("signed in"),
                        if left > 0 { format!("expires in {}m", left / 60) } else { "expired".to_string() },
                    )
                }
                Ok(None) => format!("Sign-in: none; run `kj backend login '{}'`", backend.name),
                Err(e) => format!("Sign-in: unreadable ({e})"),
            });
        }
        if let Some(t) = backend.request_timeout_secs {
            lines.push(format!("Request timeout: {t}s"));
        }
        if let Some(t) = backend.idle_timeout_secs {
            lines.push(format!("Idle timeout: {t}s"));
        }
        let endpoint = crate::llm::endpoint::endpoint_key(&backend.name, backend.base_url.as_deref())
            .map(|key| self.kernel().endpoints().get(&key).status());
        // A limit applies once the registry built the backend; the endpoint
        // then lists it.
        let applied = backend.max_concurrent.map(|_| {
            endpoint.as_ref().is_ok_and(|e| e.backends.iter().any(|(name, _)| *name == backend.name))
        });
        lines.push(match (backend.max_concurrent, applied) {
            (None, _) => "Max concurrent: unlimited".to_string(),
            (Some(n), Some(false)) => format!(
                "Max concurrent: {n}, not applied: the backend is not registered, so it sets no limit \
                 at its endpoint until `kj backend set` fixes what kept it from building"
            ),
            (Some(n), _) => format!("Max concurrent: {n}"),
        });
        let endpoint = match endpoint {
            Ok(status) => Some(status),
            Err(e) => {
                lines.push(format!("Endpoint: none ({e})"));
                None
            }
        };
        if let Some(status) = &endpoint {
            lines.extend(endpoint_lines(status));
        }
        if models.is_empty() {
            lines.push("Models: (none pinned — context windows resolve as unknown)".to_string());
        } else {
            lines.push("Models:".to_string());
            for m in &models {
                lines.push(format!("  {:<24} {}", m.model_id, model_summary(m)));
            }
        }

        let data = serde_json::json!({
            "name": backend.name,
            "kind": backend.kind,
            "base_url": backend.base_url,
            "api_key_env": backend.api_key_env,
            "api_key_file": backend.api_key_file,
            "key_optional": backend.key_optional,
            "request_timeout_secs": backend.request_timeout_secs,
            "idle_timeout_secs": backend.idle_timeout_secs,
            "max_concurrent": backend.max_concurrent,
            "max_concurrent_applied": applied,
            "endpoint": endpoint.as_ref().map(|e| serde_json::json!({
                "key": e.key,
                "limit": e.limit,
                "backends": e.backends.iter().map(|(name, limit)| serde_json::json!({
                    "name": name,
                    "max_concurrent": limit,
                })).collect::<Vec<_>>(),
                "in_flight": e.in_flight,
                "cooldown_ms": e.cooldown.map(|(left, _)| left.as_millis() as u64),
                "cooldown_status": e.cooldown.map(|(_, status)| status),
            })),
            "models": models.iter().map(|m| serde_json::json!({
                "model": m.model_id,
                "context_window": m.context_window,
                "extra": m.extra,
                "max_tokens": m.tunables.max_tokens,
                "temperature": m.tunables.temperature,
                "top_p": m.tunables.top_p,
                "effort": m.tunables.effort,
                "thinking_budget": m.tunables.thinking_budget,
                "thinking_style": m.tunables.thinking_style,
            })).collect::<Vec<_>>(),
        });
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    // One argument per `kj backend set` CLI flag / `backends` table column.
    #[allow(clippy::too_many_arguments)]
    async fn backend_set(
        &self,
        name: &str,
        kind: &str,
        base_url: Option<String>,
        api_key_env: Option<String>,
        api_key_file: Option<String>,
        key_optional: bool,
        request_timeout: Option<u64>,
        idle_timeout: Option<u64>,
        max_concurrent: Option<u32>,
        caller: &KjCaller,
    ) -> KjResult {
        if let Some(ref key_file) = api_key_file {
            if let Err(e) = self.refuse_host_read(key_file).await {
                return KjResult::Err(format!("kj backend set: {e}"));
            }
        }
        // Unknown kind fails here, naming the closed set — never a silent
        // fallback that would point a typo'd backend at the wrong API.
        let parsed_kind = match BackendKind::parse(kind) {
            Ok(k) => k,
            Err(msg) => return KjResult::Err(format!("kj backend set: {msg}")),
        };
        // Reuse the one structural validator every write surface shares.
        let mut probe = crate::llm::BackendConfig::new(name, parsed_kind);
        probe.base_url = base_url.clone();
        // The key source decides whether a decisions endpoint may be remote
        // plain http (`BackendConfig::allows_plain_http`).
        probe.api_key_env = api_key_env.clone();
        probe.api_key_file = api_key_file.clone();
        probe.key_optional = key_optional;
        probe.request_timeout_secs = request_timeout;
        probe.idle_timeout_secs = idle_timeout;
        probe.max_concurrent = max_concurrent;
        if let Err(msg) = probe.validate() {
            return KjResult::Err(format!("kj backend set: {msg}"));
        }
        // A decisions endpoint is stored as the wire was read from it.
        let allow_plain_http = probe.allows_plain_http();
        let base_url = match parsed_kind {
            BackendKind::Decisions => base_url.map(|url| {
                crate::llm::decisions::endpoint_with_plain_http(&url, allow_plain_http)
                    .map(|(_, normalized)| normalized)
                    .unwrap_or(url)
            }),
            _ => base_url,
        };

        let db = self.kernel_db().lock();
        let stored = db.upsert_backend(&BackendRow {
            backend_id: BackendId::new(),
            name: name.to_string(),
            kind: parsed_kind.as_str().to_string(),
            base_url,
            api_key_env,
            api_key_file,
            key_optional,
            request_timeout_secs: request_timeout.map(|t| t as i64),
            idle_timeout_secs: idle_timeout.map(|t| t as i64),
            max_concurrent: max_concurrent.map(i64::from),
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: caller.inv.principal_id,
        });
        match stored {
            Ok(row) => KjResult::ok(format!(
                "set backend '{}' (kind={})",
                row.name, row.kind
            )),
            Err(e) => KjResult::Err(format!("kj backend set: {e}")),
        }
    }

    /// Remove the row; a `chatgpt` backend's sign-in goes with it, so a
    /// later backend of the same name does not inherit it.
    async fn backend_remove(&self, name: &str) -> KjResult {
        let deleted = {
            let db = self.kernel_db().lock();
            let signs_in = matches!(db.get_backend_by_name(name), Ok(Some(row)) if row.kind == BackendKind::ChatGpt.as_str());
            db.delete_backend(name).map(|()| signs_in)
        };
        match deleted {
            Ok(true) => match self.kernel().credentials().remove(name).await {
                Ok(_) => KjResult::ok(format!("removed backend '{name}' and its sign-in")),
                Err(e) => KjResult::Err(format!("kj backend remove: removed '{name}', but not its sign-in: {e}")),
            },
            Ok(false) => KjResult::ok(format!("removed backend '{name}'")),
            Err(e) => KjResult::Err(format!("kj backend remove: {e}")),
        }
    }

    /// Whether the caller may run `command`. `Ok(Some)` when `catalog`
    /// authorized it (either directly or by bypassing the Ring 0 person ask
    /// under `UnlessCatalogInert`), with the characters `gate.toml` names as
    /// judges so `backend_model` re-verifies under the DB lock.
    async fn backend_access(
        &self,
        command: &BackendCommand,
        mutating: bool,
        caller: &KjCaller,
        catalog_bypass: bool,
    ) -> Result<Option<Vec<String>>, KjResult> {
        use crate::mcp::Capability;
        if matches!(command, BackendCommand::List) {
            return Ok(None);
        }
        let ordinary = self.require_cap(caller, Capability::House, "backend").and_then(|()| {
            if mutating { self.require_cap(caller, Capability::ConfigWrite, "backend") } else { Ok(()) }
        });
        let must_enforce_catalog = match ordinary {
            Ok(()) => catalog_bypass,
            Err(denied) => {
                if !command.catalog_update() || self.require_cap(caller, Capability::Catalog, "backend").is_err() {
                    return Err(denied);
                }
                true
            }
        };
        if !must_enforce_catalog {
            return Ok(None);
        }
        if !command.catalog_update() {
            return Err(KjResult::Err(
                "kj backend model set: catalog only updates inert flags on existing non-guardian model rows".to_string(),
            ));
        }
        let config = super::gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await
            .map_err(|e| KjResult::Err(format!("kj backend model set: cannot check judging models in gate.toml: {e}")))?;
        self.require_cap(caller, Capability::Catalog, "backend")?;
        // A council shadow's judge can be named by another seat's gate
        // layers without appearing in any guardian binding.
        let guardians = config.referenced_guardian_characters().into_iter().map(|(_, name)| name);
        let judges = config.councils().into_iter().filter_map(|council| council.judge);
        Ok(Some(guardians.chain(judges).collect()))
    }

    async fn backend_model(&self, cmd: BackendModelCommand, catalog_judges: Option<&[String]>) -> KjResult {
        match cmd {
            BackendModelCommand::Set {
                backend,
                model,
                context_window,
                extra,
                tunables,
            } => {
                // Keep existence, live judge check, and upsert under one DB
                // lock so no concurrent DB mutation can assign the model to a
                // guardian between check and write.
                let (backend_id, previous_row, ok_msg) = {
                    let db = self.kernel_db().lock();
                    let b = match db.get_backend_by_name(&backend) {
                        Ok(Some(b)) => b,
                        Ok(None) => {
                            return KjResult::Err(format!(
                                "kj backend model set: backend '{backend}' not found"
                            ));
                        }
                        Err(e) => return KjResult::Err(format!("kj backend model set: {e}")),
                    };
                    if let Some(json) = &extra
                        && serde_json::from_str::<serde_json::Value>(json).is_err()
                    {
                        return KjResult::Err(
                            "kj backend model set: --extra must be valid JSON".to_string(),
                        );
                    }
                    let existing = match db.list_backend_models(b.backend_id) {
                        Ok(rows) => rows.into_iter().find(|r| r.model_id == model),
                        Err(e) => return KjResult::Err(format!("kj backend model set: {e}")),
                    };
                    if let Some(configured) = catalog_judges
                        && let Err(denied) = catalog_target(&db, &b, &model, existing.is_some(), configured)
                    {
                        return denied;
                    }
                    let previous_row = existing.clone();
                    let mut row = existing.unwrap_or_else(|| BackendModelRow {
                        backend_id: b.backend_id,
                        model_id: model.clone(),
                        context_window: None,
                        extra: None,
                        tunables: Default::default(),
                        embedding_profile: None,
                    });
                    if let Some(w) = context_window { row.context_window = Some(w as i64); }
                    if extra.is_some() { row.extra = extra; }
                    if let Err(e) = tunables.apply(&mut row) {
                        return KjResult::Err(format!("kj backend model set: {e}"));
                    }
                    if let Err(e) = db.set_backend_model(&row) {
                        return KjResult::Err(format!("kj backend model set: {e}"));
                    }
                    (b.backend_id, previous_row, format!("set {backend}/{model}: {}", model_summary(&row)))
                };
                // Re-read async `gate.toml` after committing (never holding the
                // DB mutex across `.await`): if `gate.toml` became unreadable
                // or added a judge using this model during the check->lock
                // window, roll back to the previous row and refuse.
                if catalog_judges.is_some() {
                    let post_judges = match super::gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await {
                        Ok(config) => {
                            let guardians = config.referenced_guardian_characters().into_iter().map(|(_, name)| name);
                            let judges = config.councils().into_iter().filter_map(|council| council.judge);
                            Ok(guardians.chain(judges).collect::<Vec<_>>())
                        }
                        Err(e) => Err(format!("kj backend model set: cannot verify judging models in gate.toml: {e}")),
                    };
                    let conflict = match post_judges {
                        Err(err) => Some(err),
                        Ok(judges) => match self.kernel_db().lock().judge_using_model(backend_id, &model, &judges) {
                            Ok(Some(judge)) => Some(format!(
                                "kj backend model set: catalog cannot change {backend}/{model}, used by guardian or council judge '{judge}'"
                            )),
                            Ok(None) => None,
                            Err(e) => Some(format!("kj backend model set: cannot check judging models: {e}")),
                        },
                    };
                    if let Some(reason) = conflict {
                        if let Some(prev) = previous_row {
                            let _ = self.kernel_db().lock().set_backend_model(&prev);
                        }
                        return KjResult::Err(reason);
                    }
                }
                KjResult::ok(ok_msg)
            }
            BackendModelCommand::Remove { backend, model } => {
                let db = self.kernel_db().lock();
                let b = match db.get_backend_by_name(&backend) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        return KjResult::Err(format!(
                            "kj backend model remove: backend '{backend}' not found"
                        ));
                    }
                    Err(e) => return KjResult::Err(format!("kj backend model remove: {e}")),
                };
                match db.delete_backend_model(b.backend_id, &model) {
                    Ok(true) => KjResult::ok(format!("removed {backend}/{model}")),
                    Ok(false) => KjResult::Err(format!(
                        "kj backend model remove: {backend} has no model '{model}'"
                    )),
                    Err(e) => KjResult::Err(format!("kj backend model remove: {e}")),
                }
            }
        }
    }

    /// Rebuild the kernel's `LlmRegistry` from the database and swap it in.
    ///
    /// This is the live-reload mechanism: the registry is a snapshot behind
    /// `Kernel::llm()`'s `RwLock`, so every config mutation ends here and the
    /// change is visible to the very next turn — no kernel restart, and no
    /// per-request SQLite hop on the async turn path. See
    /// `llm/db_config.rs` for why swap-the-snapshot over read-through.
    pub(crate) async fn reload_llm_registry(&self) -> Result<(), String> {
        let registry = {
            let db = self.kernel_db().lock();
            crate::llm::build_llm_registry(&db, self.kernel().endpoints(), self.kernel().credentials()).map_err(|e| e.to_string())?
        };
        *self.kernel().llm().write().await = registry;
        Ok(())
    }
}

/// The `Endpoint:` block of `kj backend show`: the endpoint's limit, where
/// it comes from when backends share the endpoint, its in-flight count, and
/// its cooldown.
fn endpoint_lines(status: &crate::llm::endpoint::EndpointStatus) -> Vec<String> {
    let limit = match status.limit {
        None => "unlimited".to_string(),
        Some(n) if status.backends.len() > 1 => {
            let each: Vec<String> = status
                .backends
                .iter()
                .map(|(name, limit)| match limit {
                    Some(l) => format!("{name} {l}"),
                    None => format!("{name} unlimited"),
                })
                .collect();
            format!("{n}, the smallest of the backends here ({})", each.join(", "))
        }
        Some(n) => n.to_string(),
    };
    let cooldown = match status.cooldown {
        Some((left, code)) => format!("{} ms left after a {code} answer; no new request starts", left.as_millis()),
        None => "none".to_string(),
    };
    vec![
        format!("Endpoint: {}", status.key),
        format!("  Limit: {limit}"),
        format!("  In flight: {}", status.in_flight),
        format!("  Cooldown: {cooldown}"),
    ]
}

// Verb class: kj/effect.rs
use super::effect::{Classify, Effect};

impl Classify for BackendArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for BackendCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::List | Self::Show { .. } => Effect::Read,
            // A decision sends the state to the provider and is paid for.
            Self::Set { .. } | Self::Remove { .. } | Self::Login { .. } | Self::Logout { .. } | Self::Decide { .. } => {
                Effect::Write
            }
            Self::Model(cmd) => cmd.effect(),
        }
    }
}

impl Classify for BackendModelCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::Set { .. } | Self::Remove { .. } => Effect::Write,
        }
    }
}

/// The names in `names` that hold a `/`.
fn unaddressable_backend_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    names.into_iter().filter(|n| n.contains('/')).map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::argv;
    use crate::kj::test_helpers::character_row;
    #[test]
    fn unaddressable_backend_names_finds_slashes() {
        let found = super::unaddressable_backend_names(["deepseek", "old/name", "ok-2", "a/b/c"]);
        assert_eq!(found, vec!["old/name".to_string(), "a/b/c".to_string()]);
        assert!(super::unaddressable_backend_names(["deepseek"]).is_empty());
    }

    use super::super::test_helpers::{test_caller, test_dispatcher};
    use super::*;

    async fn seeded() -> KjDispatcher {
        let d = test_dispatcher().await;
        {
            let db = d.kernel_db().lock();
            crate::test_backends::example_backends(&db);
        }
        d.reload_llm_registry().await.unwrap();
        d
    }

    #[tokio::test]
    async fn list_data_is_an_array_of_backend_names() {
        let d = seeded().await;
        let c = test_caller();
        match d.dispatch(&argv(&["backend", "list"]), &c).await {
            KjResult::Ok { data: Some(v), .. } => {
                let names: Vec<&str> = v.as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
                assert!(names.contains(&"anthropic"), "{names:?}");
                assert!(names.contains(&"ollama"), "{names:?}");
            }
            other => panic!("expected list data: {other:?}"),
        }
    }

    /// A kernel ships no backends, so the empty list says how to configure
    /// one and how to give a character a slot on it.
    #[tokio::test]
    async fn a_kernel_with_no_backends_says_how_to_configure_one() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let list = d.dispatch(&argv(&["backend", "list"]), &c).await;
        assert!(list.is_ok(), "{}", list.message());
        for verb in ["kj backend set", "kj character model set"] {
            assert!(list.message().contains(verb), "{}", list.message());
        }
        assert!(!list.message().contains("default"), "no default backend is advertised: {}", list.message());
        let default = d.dispatch(&argv(&["backend", "default", "show"]), &c).await;
        assert!(!default.is_ok(), "`kj backend default` is gone");
    }

    /// There are no factory backends to restore, so `reseed` is not a verb.
    #[tokio::test]
    async fn reseed_is_not_a_backend_verb() {
        let d = test_dispatcher().await;
        let r = d.dispatch(&argv(&["backend", "reseed"]), &test_caller()).await;
        assert!(!r.is_ok(), "{}", r.message());
        assert!(d.kernel_db().lock().list_backends().unwrap().is_empty());
    }

    #[tokio::test]
    async fn set_rejects_an_unknown_kind_by_name() {
        let d = seeded().await;
        let c = test_caller();
        let r = d
            .dispatch(&argv(&["backend", "set", "bogus", "--kind", "bogus"]), &c)
            .await;
        match r {
            KjResult::Err(msg) => {
                assert!(msg.contains("unknown backend kind 'bogus'"), "{msg}");
                assert!(msg.contains("anthropic"), "error lists the closed set: {msg}");
            }
            other => panic!("an unknown kind must fail loud: {other:?}"),
        }
    }

    #[tokio::test]
    async fn set_rejects_openai_kind_without_a_base_url() {
        let d = seeded().await;
        let c = test_caller();
        match d
            .dispatch(&argv(&["backend", "set", "vllm", "--kind", "openai"]), &c)
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("--base-url"), "{msg}"),
            other => panic!("openai kind needs a URL: {other:?}"),
        }
        // ...and accepts it with one.
        let r = d
            .dispatch(
                &argv(&[
                    "backend", "set", "vllm", "--kind", "openai", "--base-url",
                    "http://localhost:8000/v1", "--key-optional",
                ]),
                &c,
            )
            .await;
        assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");
    }

    /// `kj backend set --kind alibaba` needs `--base-url`, and with one the
    /// backend is live under its own name.
    #[tokio::test]
    async fn set_takes_an_alibaba_backend_at_its_base_url() {
        let d = seeded().await;
        let c = test_caller();
        match d.dispatch(&argv(&["backend", "set", "alibaba-token", "--kind", "alibaba"]), &c).await {
            KjResult::Err(msg) => assert!(msg.contains("--base-url"), "{msg}"),
            other => panic!("alibaba kind needs a URL: {other:?}"),
        }
        let r = d
            .dispatch(
                &argv(&[
                    "backend", "set", "alibaba-token", "--kind", "alibaba", "--base-url",
                    "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1", "--key-optional",
                ]),
                &c,
            )
            .await;
        assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");
        let llm = d.kernel().llm().read().await;
        assert_eq!(llm.get("alibaba-token").expect("live without a restart").name(), "alibaba-token");
    }

    #[tokio::test]
    async fn a_new_backend_is_live_without_a_restart() {
        // The live-reload contract, end to end through the dispatcher.
        let d = seeded().await;
        let c = test_caller();
        assert!(d.kernel().llm().read().await.get("vllm").is_none());
        d.dispatch(
            &argv(&[
                "backend", "set", "vllm", "--kind", "openai", "--base-url",
                "http://localhost:8000/v1", "--key-optional",
            ]),
            &c,
        )
        .await;
        assert!(
            d.kernel().llm().read().await.get("vllm").is_some(),
            "the registry must see a new backend immediately"
        );
    }

    #[tokio::test]
    async fn set_confirms_registration_in_its_own_output() {
        // The success message must say the backend actually went live, not
        // just that the row was written.
        let d = seeded().await;
        let c = test_caller();
        let r = d
            .dispatch(
                &argv(&[
                    "backend", "set", "vllm", "--kind", "openai", "--base-url",
                    "http://localhost:8000/v1", "--key-optional",
                ]),
                &c,
            )
            .await;
        match r {
            KjResult::Ok { message, .. } => {
                assert!(
                    message.contains("registered and live"),
                    "success message should confirm registration: {message}"
                );
            }
            other => panic!("expected Ok: {other:?}"),
        }
    }

    #[tokio::test]
    async fn set_warns_in_its_own_output_when_the_registry_skips_it() {
        // The `backend set` clear-on-omit sharp edge: the upsert can
        // succeed (row written) while the registry warn-skips the backend
        // at build time (unresolvable key here). Before this fix, the only
        // sign was a `tracing::warn!` in the server log — the command's own
        // output claimed unqualified success. It must now say so itself.
        let d = seeded().await;
        let c = test_caller();
        let r = d
            .dispatch(
                &argv(&[
                    "backend", "set", "anthropic-broken", "--kind", "anthropic",
                    "--api-key-env", "KJ_TEST_NONEXISTENT_KEY_VAR_XYZ",
                ]),
                &c,
            )
            .await;
        match r {
            KjResult::Ok { message, .. } => {
                assert!(
                    message.contains("WARNING") && message.contains("not registered"),
                    "success message must flag the registry skip: {message}"
                );
            }
            other => panic!("the upsert itself must still succeed: {other:?}"),
        }
        assert!(
            d.kernel().llm().read().await.get("anthropic-broken").is_none(),
            "a backend with no resolvable key must not be registered"
        );
    }

    /// `kj backend set --api-key-file` refuses host-only grant files and
    /// kernel state paths through `refuse_host_read`.
    #[tokio::test]
    async fn set_refuses_host_only_grant_and_kernel_state_key_files() {
        let d = seeded().await;
        let c = test_caller();
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join("rc/actor");
        std::fs::create_dir_all(&rc).unwrap();
        let grant = rc.join("authority.toml");
        std::fs::write(&grant, "version = 1\n").unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let kernel_db = state.join("kernel.db");
        std::fs::write(&kernel_db, b"secret").unwrap();
        d.kernel().vfs().set_kernel_state(vec![state.canonicalize().unwrap()]);
        for path in [grant.to_str().unwrap(), kernel_db.to_str().unwrap()] {
            let res = d
                .dispatch(&argv(&["backend", "set", "guarded", "--kind", "openai-chat",
                    "--base-url", "https://api.example.com/v1", "--api-key-file", path]), &c)
                .await;
            assert!(matches!(res, KjResult::Err(_)), "expected refusal for {path}: {res:?}");
            assert!(d.kernel_db().lock().get_backend_by_name("guarded").unwrap().is_none(),
                "must not store backend referencing {path}");
        }
    }

    /// `kj backend set --kind decisions` takes the full Decisions endpoint and
    /// a key file, registers a Decisions client, and `show` names the API it
    /// speaks and the key variable it falls back to. A chat-completions URL
    /// is refused with both endpoints named, and nothing is written.
    ///
    /// Falsified by a decisions backend that registers on a URL that is not
    /// a Decisions endpoint, or a `show` that does not say which API.
    #[tokio::test]
    async fn set_registers_a_decisions_backend_and_show_names_its_api() {
        let d = seeded().await;
        let c = test_caller();
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("gemini-key");
        std::fs::write(&key, "AIza-test\n").unwrap();
        let key = key.to_str().unwrap();

        let refused = d
            .dispatch(&argv(&["backend", "set", "gem", "--kind", "decisions", "--base-url",
                "https://generativelanguage.googleapis.com/v1beta", "--api-key-file", key]), &c)
            .await;
        assert!(
            matches!(&refused, KjResult::Err(m) if m.contains(crate::llm::decisions::GEMINI_DECISIONS_URL)
                && m.contains(crate::llm::decisions::OPENROUTER_DECISIONS_URL)),
            "{refused:?}"
        );
        assert!(d.kernel().llm().read().await.get("gem").is_none());

        let with_slash = format!("{}/", crate::llm::decisions::GEMINI_DECISIONS_URL);
        let set = d
            .dispatch(&argv(&["backend", "set", "gem", "--kind", "decisions", "--base-url", &with_slash,
                "--api-key-file", key]), &c)
            .await;
        assert!(matches!(&set, KjResult::Ok { .. }), "{set:?}");
        let stored = d.kernel_db().lock().get_backend_by_name("gem").unwrap().unwrap().base_url;
        assert_eq!(stored.as_deref(), Some(crate::llm::decisions::GEMINI_DECISIONS_URL), "the stored URL is normalized");
        let provider = d.kernel().llm().read().await.get("gem").expect("the decisions backend registered");
        assert_eq!(provider.decisions().map(|c| c.wire()), Some(crate::llm::decisions::Wire::Gemini));

        match d.dispatch(&argv(&["backend", "show", "gem"]), &c).await {
            KjResult::Ok { message, .. } => {
                assert!(message.contains("Speaks: Gemini Decisions API"), "{message}");
                assert!(message.contains("Key env: GEMINI_API_KEY"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The emitted `--help` of `set` and `decide` names the OpenAI endpoint, key
    /// variable and model, and the keyless plain-http gateway rule.
    ///
    /// Falsified by help text that omits OpenAI or leaves the plain-http
    /// condition unstated.
    #[tokio::test]
    async fn help_names_openai_decisions_and_the_keyless_gateway_rule() {
        let d = seeded().await;
        let c = test_caller();
        let set = match d.dispatch(&argv(&["backend", "set", "--help"]), &c).await {
            KjResult::Ok { message, .. } => message,
            other => panic!("{other:?}"),
        };
        for needle in [
            "openai-chat", "openai-responses",
            "OpenRouter, Gemini, or OpenAI",
            "https://api.openai.com/v1/decisions",
            "OPENAI_API_KEY",
            "http://gateway.example.ts.net/v1/decisions",
            "--key-optional",
            "no --api-key-env or --api-key-file",
            "sends no auth header",
        ] {
            let flat = set.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(flat.contains(needle), "set --help lacks {needle:?}:\n{set}");
        }
        let decide = match d.dispatch(&argv(&["backend", "decide", "--help"]), &c).await {
            KjResult::Ok { message, .. } => message,
            other => panic!("{other:?}"),
        };
        let flat = decide.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("gpt-6-luna (OpenAI)"), "decide --help lacks gpt-6-luna:\n{decide}");
    }

    /// `kj backend set --kind decisions` takes OpenAI's hosted endpoint with
    /// a key file; `show` names the API and `OPENAI_API_KEY`, and the
    /// registry offers its model.
    ///
    /// Falsified by an OpenAI Decisions URL that does not register, or a
    /// `show` that names another API or key variable.
    #[tokio::test]
    async fn set_registers_an_openai_decisions_backend_and_show_names_its_api() {
        let d = seeded().await;
        let c = test_caller();
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("openai-key");
        std::fs::write(&key, "sk-openai\n").unwrap();
        let url = format!("{}/", crate::llm::decisions::OPENAI_DECISIONS_URL);
        let set = d
            .dispatch(&argv(&["backend", "set", "oa", "--kind", "decisions", "--base-url", &url,
                "--api-key-file", key.to_str().unwrap()]), &c)
            .await;
        assert!(matches!(&set, KjResult::Ok { .. }), "{set:?}");
        let stored = d.kernel_db().lock().get_backend_by_name("oa").unwrap().unwrap().base_url;
        assert_eq!(stored.as_deref(), Some(crate::llm::decisions::OPENAI_DECISIONS_URL));
        let provider = d.kernel().llm().read().await.get("oa").expect("the decisions backend registered");
        assert_eq!(provider.decisions().map(|c| c.wire()), Some(crate::llm::decisions::Wire::OpenAi));
        assert_eq!(provider.available_models(), vec!["gpt-6-luna"]);
        match d.dispatch(&argv(&["backend", "show", "oa"]), &c).await {
            KjResult::Ok { message, .. } => {
                assert!(message.contains("Speaks: OpenAI Decisions API"), "{message}");
                assert!(message.contains("Key env: OPENAI_API_KEY"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// A decisions gateway on remote plain http is accepted only with
    /// `--key-optional` and no key source, and it registers a client that
    /// sends no key. Every other spelling is refused and writes nothing.
    ///
    /// Falsified by remote http that registers without `--key-optional`, or
    /// beside `--api-key-env` or `--api-key-file`, or a `show` that cannot
    /// read the endpoint it stored.
    #[tokio::test]
    async fn set_allows_remote_plain_http_only_for_a_keyless_decisions_backend() {
        let d = seeded().await;
        let c = test_caller();
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "sk-test\n").unwrap();
        let key = key.to_str().unwrap();
        let gateway = "http://gateway.test/v1/decisions";

        for (case, flags) in [
            ("no --key-optional", vec![]),
            ("--key-optional with --api-key-env", vec!["--key-optional", "--api-key-env", "OPENAI_API_KEY"]),
            ("--key-optional with --api-key-file", vec!["--key-optional", "--api-key-file", key]),
            ("a key file without --key-optional", vec!["--api-key-file", key]),
        ] {
            let mut words = vec!["backend", "set", "gw", "--kind", "decisions", "--base-url", gateway];
            words.extend(flags);
            match d.dispatch(&argv(&words), &c).await {
                KjResult::Err(m) => assert!(m.contains("http") && m.contains("kind 'decisions'"), "{case}: {m}"),
                other => panic!("{case}: remote plain http must be refused: {other:?}"),
            }
            assert!(d.kernel_db().lock().get_backend_by_name("gw").unwrap().is_none(), "{case}: nothing was written");
        }

        let with_slash = format!("{gateway}/");
        let set = d
            .dispatch(&argv(&["backend", "set", "gw", "--kind", "decisions", "--base-url", &with_slash, "--key-optional"]), &c)
            .await;
        assert!(matches!(&set, KjResult::Ok { message, .. } if message.contains("registered and live")), "{set:?}");
        let stored = d.kernel_db().lock().get_backend_by_name("gw").unwrap().unwrap().base_url;
        assert_eq!(stored.as_deref(), Some(gateway), "the stored URL is normalized");
        let provider = d.kernel().llm().read().await.get("gw").expect("the keyless gateway registered");
        assert_eq!(provider.decisions().map(|c| c.wire()), Some(crate::llm::decisions::Wire::OpenAi));
        match d.dispatch(&argv(&["backend", "show", "gw"]), &c).await {
            KjResult::Ok { message, .. } => {
                assert!(message.contains("Speaks: OpenAI Decisions API"), "{message}");
                assert!(message.contains("Key optional: true") && message.contains("Key env: (none)"), "{message}");
            }
            other => panic!("{other:?}"),
        }

        // Re-declaring it with a key source drops the allowance: the row is refused and the old one stays.
        let rekeyed = d
            .dispatch(&argv(&["backend", "set", "gw", "--kind", "decisions", "--base-url", gateway, "--key-optional",
                "--api-key-file", key]), &c)
            .await;
        assert!(matches!(&rekeyed, KjResult::Err(_)), "{rekeyed:?}");
        assert!(d.kernel().llm().read().await.get("gw").is_some());
    }

    /// `kj backend decide` over the OpenAI wire on a keyless backend sends the
    /// array-shaped request with no auth header and prints the array-shaped
    /// reply's probabilities.
    ///
    /// Falsified by a keyless decide that sends a placeholder key, or an
    /// OpenAI decide that reads the reply as a map.
    #[tokio::test]
    async fn decide_asks_the_openai_wire_keyless() {
        use kaijutsu_council::test_server::{reply, serve};
        let d = seeded().await;
        let c = test_caller();
        let answer = r#"{"model":"gpt-6-luna","answers":[{"type":"choice","name":"q","choice":"ask",
            "probabilities":[{"value":"allow","probability":0.25},{"value":"ask","probability":0.75}],"confidence":0.75}],
            "usage":{"input_tokens":145,"output_tokens":0,"total_tokens":145}}"#;
        let (base, seen) = serve(vec![reply(200, answer)]).await;
        let url = format!("{base}/v1/decisions");
        let set = d
            .dispatch(&argv(&["backend", "set", "gw", "--kind", "decisions", "--base-url", &url, "--key-optional"]), &c)
            .await;
        assert!(matches!(&set, KjResult::Ok { .. }), "{set:?}");

        let asked = d
            .dispatch(&argv(&["backend", "decide", "gw", "gpt-6-luna", "--state", "I was charged twice for my order.",
                "--question", "Which department?", "--option", "allow=billing", "--option", "ask=technical"]), &c)
            .await;
        match asked {
            KjResult::Ok { message, .. } => {
                for needle in ["choice: ask", "allow 0.250", "ask   0.750", "model: gpt-6-luna", "145 in"] {
                    assert!(message.contains(needle), "missing {needle:?}: {message}");
                }
            }
            other => panic!("{other:?}"),
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/v1/decisions");
        assert_eq!(seen[0].header("authorization"), None);
        assert_eq!(seen[0].header("x-goog-api-key"), None);
        let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(body["input"], "I was charged twice for my order.");
        assert_eq!(body["questions"][0]["name"], "q");
        assert_eq!(body["questions"][0]["choices"][1], serde_json::json!({"value": "ask", "description": "technical"}));
    }

    /// `kj backend decide` asks a decisions backend one choice question and
    /// prints every option's probability. A malformed option, or a backend
    /// of another kind, is refused before anything is sent.
    ///
    /// Falsified by a decide that reaches the provider with a bad option, or
    /// that prints a choice without its probabilities.
    #[tokio::test]
    async fn decide_asks_one_choice_by_hand() {
        use kaijutsu_council::test_server::{reply, serve};
        let d = seeded().await;
        let ctx = super::super::test_helpers::register_context(&d, Some("prober"), None, kaijutsu_types::PrincipalId::new());
        let mut binding = crate::mcp::ContextToolBinding::new();
        for cap in [crate::mcp::Capability::House, crate::mcp::Capability::ConfigWrite] {
            binding.grant(cap);
        }
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        let c = super::super::test_helpers::performer_caller(&d, ctx);
        let answer = r#"{"model":"typesafe/jev-1.13-20260917","answers":{"q":{"type":"choice","choice":"ask",
            "probabilities":{"allow":0.25,"ask":0.75},"confidence":0.75}},"usage":{"input_tokens":12,"output_tokens":3,"cost":0.00001,
            "input_tokens_details":{"cached_tokens":8}}}"#;
        let (base, seen) = serve(vec![reply(200, answer)]).await;
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "sk-or").unwrap();
        let url = format!("{base}/api/alpha/decisions");
        // A person allowed the set; only the decide is under test.
        let set = d
            .dispatch_allowed(&argv(&["backend", "set", "jev", "--kind", "decisions", "--base-url", &url,
                "--api-key-file", key.to_str().unwrap()]), &c, true)
            .await;
        assert!(matches!(&set, KjResult::Ok { .. }), "{set:?}");

        let ask = |options: &[&str]| {
            let mut words = vec!["backend", "decide", "jev", "typesafe/jev-1.13", "--state", "cmd: git push", "--question", "Run it?"];
            for o in options {
                words.extend(["--option", o]);
            }
            argv(&words)
        };
        match d.dispatch(&ask(&["allow"]), &c).await {
            KjResult::Err(m) => assert!(m.contains("LABEL=MEANING") && m.contains("allow"), "{m}"),
            other => panic!("an option with no meaning is refused: {other:?}"),
        }
        match d.dispatch(&ask(&["allow=runs"]), &c).await {
            KjResult::Err(m) => assert!(m.contains("2 to 255"), "{m}"),
            other => panic!("one option is refused: {other:?}"),
        }
        assert!(seen.lock().unwrap().is_empty(), "nothing was sent for a refused question");

        match d.dispatch(&ask(&["allow=routine", "ask=needs a person"]), &c).await {
            KjResult::Ok { message, .. } => {
                for needle in ["choice: ask", "allow 0.250", "ask   0.750", "typesafe/jev-1.13-20260917", "12 in"] {
                    assert!(message.contains(needle), "missing {needle:?}: {message}");
                }
            }
            other => panic!("{other:?}"),
        }
        let body: serde_json::Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        assert_eq!(body["questions"]["q"]["criteria"]["ask"], "needs a person");
        // The cached count the reply reported is kept with the call's spend.
        let cached: i64 = d.kernel_db().lock().conn_for_ledger()
            .query_row("SELECT cache_read_tokens FROM side_calls", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cached, 8);
        // The cost the provider reported is kept on the asking context.
        let info = d.dispatch(&argv(&["context", "info", "."]), &c).await;
        match &info {
            KjResult::Ok { message, data, .. } => {
                assert!(message.contains("Cost (probe): "), "{message}");
                let probe = &data.as_ref().unwrap()["side_costs"]["probe"];
                assert_eq!((&probe["micros"], &probe["priced_calls"]), (&serde_json::json!(10), &serde_json::json!(1)), "{probe}");
            }
            other => panic!("{other:?}"),
        }

        match d.dispatch(&argv(&["backend", "decide", "ollama", "m", "--state", "s", "--question", "q",
            "--option", "a=x", "--option", "b=y"]), &c).await {
            KjResult::Err(m) => assert!(m.contains("kind 'decisions'"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    /// `kj backend login` signs a `chatgpt` backend in by paste-back: the
    /// first call prints the address to open, a callback from another attempt
    /// is refused, and `logout` clears the waiting sign-in. A keyed backend
    /// cannot sign in.
    ///
    /// Falsified by a login URL that does not register a client, a callback
    /// accepted without its attempt's state, or login on an `openai` backend.
    #[tokio::test]
    async fn login_signs_a_chatgpt_backend_in_by_paste_back() {
        let d = seeded().await;
        let c = test_caller();
        let set = d.dispatch(&argv(&["backend", "set", "gpt-plan", "--kind", "chatgpt"]), &c).await;
        assert!(matches!(&set, KjResult::Ok { message, .. } if message.contains("kj backend login 'gpt-plan'")), "{set:?}");
        assert!(d.kernel().llm().read().await.get("gpt-plan").is_some(), "a chatgpt backend registers before sign-in");

        let message = match d.dispatch(&argv(&["backend", "login", "gpt-plan"]), &c).await {
            KjResult::Ok { message, .. } => message,
            other => panic!("expected the sign-in address: {other:?}"),
        };
        assert!(message.contains("https://auth.openai.com/api/accounts/authorize?client_id=dynamic_agent_client"), "{message}");
        assert!(message.contains("--callback"), "the output says how to finish: {message}");

        let stray = "http://127.0.0.1:1455/auth/callback?code=c&state=not-this-one";
        match d.dispatch(&argv(&["backend", "login", "gpt-plan", "--callback", stray]), &c).await {
            KjResult::Err(m) => assert!(m.contains("state does not match"), "{m}"),
            other => panic!("a stray callback must be refused: {other:?}"),
        }

        match d.dispatch(&argv(&["backend", "show", "gpt-plan"]), &c).await {
            KjResult::Ok { message, .. } => assert!(message.contains("Sign-in: none"), "{message}"),
            other => panic!("{other:?}"),
        }

        let out = d.dispatch(&argv(&["backend", "logout", "gpt-plan"]), &c).await;
        assert!(matches!(&out, KjResult::Ok { message, .. } if message.contains("was not signed in")), "{out:?}");
        match d.dispatch(&argv(&["backend", "login", "gpt-plan", "--callback", stray]), &c).await {
            KjResult::Err(m) => assert!(m.contains("no sign-in is waiting"), "{m}"),
            other => panic!("logout clears the waiting sign-in: {other:?}"),
        }

        match d.dispatch(&argv(&["backend", "login", "ollama"]), &c).await {
            KjResult::Err(m) => assert!(m.contains("kind 'chatgpt'"), "{m}"),
            other => panic!("a keyed backend cannot sign in: {other:?}"),
        }

        // Removing the backend takes its sign-in with it.
        let dir = d.kernel().credentials().clone();
        assert!(dir.begin_sign_in("gpt-plan").is_ok());
        let out = d.dispatch(&argv(&["backend", "remove", "gpt-plan"]), &c).await;
        assert!(matches!(&out, KjResult::Ok { message, .. } if message.contains("its sign-in")), "{out:?}");
        match d.dispatch(&argv(&["backend", "login", "gpt-plan", "--callback", stray]), &c).await {
            KjResult::Err(m) => assert!(m.contains("not found"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    /// A model is written `<backend>/<model>` and split at the first `/`, so
    /// a backend name with a `/` could not be addressed: `backend set` refuses
    /// it and stores nothing.
    #[tokio::test]
    async fn backend_set_refuses_a_name_with_a_slash() {
        let d = seeded().await;
        let c = test_caller();
        let r = d.dispatch(&argv(&["backend", "set", "zai/glm", "--kind", "deepseek"]), &c).await;
        match r {
            KjResult::Err(m) => assert!(m.contains("must not contain '/'"), "{m}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(d.kernel_db().lock().get_backend_by_name("zai/glm").unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_is_refused_while_an_alias_points_at_the_backend() {
        let d = seeded().await;
        let c = test_caller();
        // A kernel ships no aliases, so make one first.
        d.dispatch(
            &argv(&["alias", "set", "local", "--backend", "ollama", "--model", "gemma4:31b"]),
            &c,
        )
        .await;
        match d.dispatch(&argv(&["backend", "remove", "ollama"]), &c).await {
            KjResult::Err(msg) => {
                assert!(msg.contains("still referenced"), "{msg}");
                assert!(msg.contains("local"), "names the referent: {msg}");
            }
            other => panic!("a referenced backend must not vanish: {other:?}"),
        }
    }

    /// A context's slot names a backend for as long as the context exists,
    /// and slots are never changed, so the backend cannot be removed: the
    /// refusal says which contexts hold it.
    ///
    /// Falsified by a removal that ignores `context_slots`.
    #[tokio::test]
    async fn remove_is_refused_while_a_context_slot_names_the_backend() {
        let d = seeded().await;
        let c = test_caller();
        let principal = kaijutsu_types::PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("coder".into()),
                ..character_row(principal, "bound")
            }).unwrap();
            db.seed_test_slots(principal, "deepseek", "deepseek-flash", &["model"]).unwrap();
        }
        let ctx = crate::kj::test_helpers::register_context(&d, Some("bound-ctx"), None, principal);
        d.kernel_db().lock().assign_stand_in_character(ctx, principal).unwrap();
        let r = d.dispatch(&argv(&["backend", "rm", "deepseek"]), &c).await;
        assert!(!r.is_ok(), "a bound backend must not be removed: {}", r.message());
        assert!(r.message().contains("context slots of"), "{}", r.message());
        assert!(d.kernel_db().lock().get_backend_by_name("deepseek").unwrap().is_some());
    }
    /// The embedding model is a model on a backend, so the backend cannot go
    /// while the semantic index names it; the refusal says so.
    ///
    /// Falsified by a removal that ignores `embedding_config`.
    #[tokio::test]
    async fn remove_is_refused_while_the_embedding_model_is_on_the_backend() {
        let d = seeded().await;
        let c = test_caller();
        for step in [
            &["backend", "model", "set", "ollama", "embeddinggemma-2", "--embedding-profile", "embeddinggemma"][..],
            &["embedding", "set", "ollama/embeddinggemma-2", "--dimensions", "768"][..],
        ] {
            let r = d.dispatch(&argv(step), &c).await;
            assert!(r.is_ok(), "{step:?}: {}", r.message());
        }
        let r = d.dispatch(&argv(&["backend", "remove", "ollama"]), &c).await;
        assert!(!r.is_ok(), "the embedding backend must not be removed: {}", r.message());
        assert!(r.message().contains("ollama/embeddinggemma-2") && r.message().contains("kj embedding"),
            "names the referent: {}", r.message());
        assert!(d.kernel_db().lock().get_backend_by_name("ollama").unwrap().is_some());
    }

    #[tokio::test]
    async fn an_unreferenced_backend_removes_cleanly() {
        let d = seeded().await;
        let c = test_caller();
        let r = d.dispatch(&argv(&["backend", "remove", "gpt"]), &c).await;
        assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");
        assert!(d.kernel().llm().read().await.get("gpt").is_none());
    }

    #[tokio::test]
    async fn model_set_pins_a_window_and_the_registry_sees_it() {
        let d = seeded().await;
        let c = test_caller();
        assert_eq!(
            d.kernel().llm().read().await.context_window_for("gpt", "gpt-5.6-terra"),
            None,
            "unpinned models start unknown, never guessed"
        );
        d.dispatch(
            &argv(&[
                "backend", "model", "set", "gpt", "gpt-5.6-terra", "--context-window", "400000",
            ]),
            &c,
        )
        .await;
        assert_eq!(
            d.kernel().llm().read().await.context_window_for("gpt", "gpt-5.6-terra"),
            Some(400_000)
        );
    }

    /// A model's tunables are set on its row; only the flags given change, so
    /// setting an output budget keeps the pinned window. The registry and
    /// `kj backend show` both see them.
    #[tokio::test]
    async fn model_set_tunes_a_model_without_clearing_its_window() {
        let d = seeded().await;
        let c = test_caller();
        let set = |args: &'static [&'static str]| {
            let mut v = vec!["backend", "model", "set", "gpt", "gpt-5.6-terra"];
            v.extend_from_slice(args);
            argv(&v)
        };
        let r = d.dispatch(&set(&["--context-window", "400000"]), &c).await;
        assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");
        let r = d.dispatch(&set(&["--max-tokens", "65536", "--effort", "high", "--temperature", "1.0"]), &c).await;
        assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");

        let registry = d.kernel().llm().read().await;
        assert_eq!(registry.context_window_for("gpt", "gpt-5.6-terra"), Some(400_000), "the window stays");
        let t = registry.backend_config("gpt").and_then(|b| b.model_tunables("gpt-5.6-terra")).cloned().expect("the model's row");
        assert_eq!(t.max_tokens, Some(65536));
        assert_eq!(t.effort.as_deref(), Some("high"));
        assert_eq!(t.temperature, Some(1.0));
        drop(registry);

        let shown = d.dispatch(&argv(&["backend", "show", "gpt"]), &c).await;
        let message = shown.message();
        assert!(message.contains("gpt-5.6-terra") && message.contains("max_tokens=65536")
            && message.contains("effort=high"), "{message}");
        match shown {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["models"][0]["max_tokens"], 65536);
                assert_eq!(v["models"][0]["effort"], "high");
            }
            other => panic!("show returns its record: {other:?}"),
        }
    }

    /// A set tunable can be unset with `--clear` on a model row; an empty
    /// string is refused rather than stored and sent to the provider.
    #[tokio::test]
    async fn clear_returns_a_tunable_to_the_next_level() {
        let d = seeded().await;
        let c = test_caller();
        let run = |args: &[&str]| argv(args);
        let ok = |r: &KjResult| assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");
        ok(&d.dispatch(&run(&["backend", "model", "set", "gpt", "gpt-5.6-terra", "--context-window", "400000",
            "--max-tokens", "65536", "--effort", "high"]), &c).await);

        ok(&d.dispatch(&run(&["backend", "model", "set", "gpt", "gpt-5.6-terra", "--clear", "max-tokens"]), &c).await);
        let registry = d.kernel().llm().read().await;
        let t = registry.backend_config("gpt").and_then(|b| b.model_tunables("gpt-5.6-terra")).cloned().expect("the model's row");
        assert_eq!(t.max_tokens, None, "a cleared value is unset, not defaulted");
        assert_eq!(t.effort.as_deref(), Some("high"), "other fields stay");
        assert_eq!(registry.context_window_for("gpt", "gpt-5.6-terra"), Some(400_000));
        drop(registry);

        match d.dispatch(&run(&["backend", "model", "set", "gpt", "gpt-5.6-terra", "--clear", "colour"]), &c).await {
            KjResult::Err(m) => assert!(m.contains("colour") && m.contains("effort"), "names the field and the choices: {m}"),
            other => panic!("an unknown field is refused: {other:?}"),
        }
        match d.dispatch(&run(&["backend", "model", "set", "gpt", "gpt-5.6-terra", "--effort", ""]), &c).await {
            KjResult::Err(m) => assert!(m.contains("effort"), "{m}"),
            other => panic!("an empty effort is refused, not sent: {other:?}"),
        }
        match d.dispatch(&run(&["backend", "model", "set", "gpt", "gpt-5.6-terra", "--effort", "low", "--clear", "effort"]), &c).await {
            KjResult::Err(m) => assert!(m.contains("effort"), "{m}"),
            other => panic!("setting and clearing one field is refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn model_set_rejects_a_zero_window() {
        let d = seeded().await;
        let c = test_caller();
        match d
            .dispatch(
                &argv(&[
                    "backend", "model", "set", "gpt", "gpt-5.6-terra", "--context-window", "0",
                ]),
                &c,
            )
            .await
        {
            KjResult::Err(msg) => assert!(msg.contains("positive"), "{msg}"),
            other => panic!("a zero window is a typo, not a small window: {other:?}"),
        }
    }

    /// `--idle-timeout` is stored, shown, and refused at zero — the same
    /// discipline as `--request-timeout`. The stream reads it per backend
    /// (`kaijutsu-server`'s `StreamTimeouts`).
    #[tokio::test]
    async fn set_stores_the_idle_timeout_and_show_reports_it() {
        let d = seeded().await;
        let c = test_caller();
        let r = d
            .dispatch(
                &argv(&["backend", "set", "summit", "--kind", "openai", "--base-url", "http://summit:8000/v1", "--key-optional", "--idle-timeout", "600"]),
                &c,
            )
            .await;
        assert!(r.is_ok(), "{r:?}");
        let shown = d.dispatch(&argv(&["backend", "show", "summit"]), &c).await;
        let (text, data) = match &shown {
            KjResult::Ok { message, data: Some(data), .. } => (message.clone(), data.clone()),
            other => panic!("{other:?}"),
        };
        assert!(text.contains("Idle timeout: 600s"), "{text}");
        assert_eq!(data["idle_timeout_secs"].as_u64(), Some(600), "{data}");
        let zero = d
            .dispatch(
                &argv(&["backend", "set", "summit", "--kind", "openai", "--base-url", "http://summit:8000/v1", "--key-optional", "--idle-timeout", "0"]),
                &c,
            )
            .await;
        assert!(!zero.is_ok(), "zero is refused: {zero:?}");
        assert!(zero.message().contains("--idle-timeout must be a positive number"), "{}", zero.message());
    }

    #[tokio::test]
    async fn show_reports_key_source_never_key_material() {
        // SAFETY: single-threaded test.
        unsafe {
            std::env::set_var("ANTHROPIC_API_KEY", "sk-super-secret-value");
        }
        let d = seeded().await;
        let c = test_caller();
        let r = d.dispatch(&argv(&["backend", "show", "anthropic"]), &c).await;
        let text = match &r {
            KjResult::Ok { message, .. } => message.clone(),
            other => panic!("{other:?}"),
        };
        assert!(text.contains("ANTHROPIC_API_KEY"), "names the env var: {text}");
        assert!(
            !text.contains("sk-super-secret-value"),
            "the key VALUE must never be printed: {text}"
        );
        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("ANTHROPIC_API_KEY");
        }
    }

    #[tokio::test]
    async fn two_backends_at_one_origin_share_one_limiter_and_show_says_so() {
        let d = seeded().await;
        let c = test_caller();
        for args in [
            &["backend", "set", "nagaya", "--kind", "council", "--base-url", "http://nagaya:8091", "--max-concurrent", "4"][..],
            &["backend", "set", "summit", "--kind", "openai", "--base-url", "http://nagaya:8091/v1", "--key-optional",
              "--max-concurrent", "2"][..],
        ] {
            let r = d.dispatch(&argv(args), &c).await;
            assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");
        }
        {
            let llm = d.kernel().llm().read().await;
            let (a, b) = (llm.get("nagaya").unwrap(), llm.get("summit").unwrap());
            assert!(std::sync::Arc::ptr_eq(a.endpoint().unwrap(), b.endpoint().unwrap()), "one limiter per origin");
        }
        match d.dispatch(&argv(&["backend", "show", "nagaya"]), &c).await {
            KjResult::Ok { message: text, data: Some(data), .. } => {
                assert!(text.contains("Max concurrent: 4\n"), "{text}");
                assert!(text.contains("Endpoint: http://nagaya:8091\n"), "{text}");
                assert!(text.contains("  Limit: 2, the smallest of the backends here (nagaya 4, summit 2)\n"), "{text}");
                assert!(text.contains("  In flight: 0\n"), "{text}");
                assert!(text.contains("  Cooldown: none"), "{text}");
                assert_eq!(data["max_concurrent"], 4);
                assert_eq!(data["endpoint"]["key"], "http://nagaya:8091");
                assert_eq!(data["endpoint"]["limit"], 2);
                assert_eq!(data["endpoint"]["in_flight"], 0);
            }
            other => panic!("expected show text and data: {other:?}"),
        }
    }

    #[tokio::test]
    async fn set_refuses_a_max_concurrent_of_zero() {
        let d = seeded().await;
        let c = test_caller();
        let r = d
            .dispatch(&argv(&["backend", "set", "nagaya", "--kind", "council", "--base-url", "http://nagaya:8091", "--max-concurrent", "0"]), &c)
            .await;
        match r {
            KjResult::Err(msg) => assert!(msg.contains("--max-concurrent must be at least 1"), "{msg}"),
            other => panic!("a limit of 0 must fail: {other:?}"),
        }
    }

    /// `kj backend show` says a backend's limit is not applied when the
    /// backend did not build.
    #[tokio::test]
    async fn show_says_a_limit_is_not_applied_when_its_backend_did_not_build() {
        let d = seeded().await;
        let c = test_caller();
        let args = ["backend", "set", "broken", "--kind", "anthropic", "--base-url", "http://nagaya:8091",
            "--api-key-env", "KJ_TEST_NO_SUCH_KEY", "--max-concurrent", "1"];
        let r = d.dispatch(&argv(&args), &c).await;
        assert!(matches!(r, KjResult::Ok { .. }), "{r:?}");
        match d.dispatch(&argv(&["backend", "show", "broken"]), &c).await {
            KjResult::Ok { message: text, data: Some(data), .. } => {
                assert!(text.contains("Max concurrent: 1, not applied: the backend is not registered"), "{text}");
                assert!(text.contains("  Limit: unlimited\n"), "{text}");
                assert_eq!(data["max_concurrent_applied"], false);
            }
            other => panic!("expected show text and data: {other:?}"),
        }
    }
}
