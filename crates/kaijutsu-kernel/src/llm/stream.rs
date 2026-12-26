//! Provider-agnostic streaming primitives (`StreamEvent`, `BuildOpts`, `UsageExtra`).

use serde::{Deserialize, Serialize};

use super::ToolDefinition;
use super::config::SlotTunables;

/// Live token-rate, phase, and entropy telemetry updated in place while a
/// `council` generation streams.
#[derive(Debug, Default)]
pub struct LiveCouncilStats {
    pub phase: parking_lot::Mutex<Option<&'static str>>,
    pub tps_tenths: std::sync::atomic::AtomicU32,
    pub ttft_ms: std::sync::atomic::AtomicU32,
    pub entropy_spark: parking_lot::Mutex<Option<String>>,
}

impl LiveCouncilStats {
    pub fn snapshot(&self) -> (Option<&'static str>, u32, u32, Option<String>) {
        (
            *self.phase.lock(),
            self.tps_tenths.load(std::sync::atomic::Ordering::Relaxed),
            self.ttft_ms.load(std::sync::atomic::Ordering::Relaxed),
            self.entropy_spark.lock().clone(),
        )
    }
}
/// Streamed event from a provider completion (`*Start` / `*Delta` / `*End`, `ToolUse`, `Done` / `Error`).
/// Providers must bracket each content block and close it before `ToolUse` or `Done`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StreamEvent {
    ThinkingStart,
    ThinkingDelta(String),
    /// End of a thinking block. `signature` is the provider's continuity token
    /// (dropped on replay by providers that did not produce it).
    ThinkingEnd {
        signature: Option<String>,
    },
    TextStart,
    TextDelta(String),
    TextEnd,
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        /// Provider continuity signature (e.g. Gemini `thoughtSignature`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// The provider's record of the open text block, before its `TextEnd`: its
    /// citations and, from the Responses API, the message's `phase`.
    TextCitations(super::ProviderRaw),
    /// The provider called one of its hosted tools; the kernel records it
    /// and never runs it.
    HostedCall {
        id: String,
        name: String,
        input: serde_json::Value,
        raw: super::ProviderRaw,
    },
    /// The provider's result for a `HostedCall`. `content` is the readable
    /// summary.
    HostedResult {
        call_id: String,
        name: String,
        content: String,
        is_error: bool,
        raw: super::ProviderRaw,
    },
    /// Tool call whose arguments failed to parse as JSON (often output-ceiling truncation).
    ToolUseInvalid {
        id: String,
        name: String,
        arguments: String,
        error: String,
    },
    /// Reserved for symmetry; tool results are authored by the runtime, never emitted on the stream.
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
    Done {
        stop_reason: Option<String>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        extra: Option<UsageExtra>,
    },
    Error(StreamError),
}

/// Whether sending the same request again can succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDisposition {
    /// A provider-side hiccup: retry under the bounded backoff.
    Transient,
    /// The same request fails the same way: stop and report it.
    Permanent,
}

/// Provider error codes that decline a request on policy grounds.
const REFUSAL_CODES: &[&str] = &["cyber_policy"];

/// How a request was shaped, for the log line of a refused one: counts and
/// sizes, and the last few messages by role and block kind. It carries no
/// text from the system prompt, the history, the tool descriptions, or any
/// result.
pub fn request_shape(opts: &BuildOpts, messages: &[super::Message]) -> String {
    use super::{ContentBlock, MessageContent, Role};
    let (mut users, mut assistants, mut systems) = (0, 0, 0);
    let (mut tool_calls, mut tool_results, mut reasoning, mut media) = (0, 0, 0, 0);
    let (mut text_bytes, mut largest) = (0usize, 0usize);
    let mut tail: Vec<String> = Vec::new();
    for message in messages {
        match message.role {
            Role::User => users += 1,
            Role::Assistant => assistants += 1,
            Role::System => systems += 1,
        }
        let (kinds, bytes) = match &message.content {
            MessageContent::Text(text) => ("text".to_string(), text.len()),
            MessageContent::Blocks(blocks) => {
                let mut kinds: Vec<&str> = Vec::new();
                let mut bytes = 0;
                for block in blocks {
                    let (kind, size) = match block {
                        ContentBlock::Text { text } => ("text", text.len()),
                        ContentBlock::ToolUse { input, .. } => {
                            tool_calls += 1;
                            ("tool_call", input.to_string().len())
                        }
                        ContentBlock::ToolResult { content, .. } => {
                            tool_results += 1;
                            ("tool_result", content.len())
                        }
                        ContentBlock::Media { .. } => {
                            media += 1;
                            ("media", 0)
                        }
                        ContentBlock::HostedCall { raw, .. } => ("hosted_call", raw.block.to_string().len()),
                        ContentBlock::HostedResult { raw, .. } => ("hosted_result", raw.block.to_string().len()),
                        ContentBlock::CitedText { text, .. } => ("cited_text", text.len()),
                        ContentBlock::Effort { .. } => ("effort", 0),
                        ContentBlock::Reasoning { text, .. } => {
                            reasoning += 1;
                            ("reasoning", text.len())
                        }
                    };
                    if !kinds.contains(&kind) {
                        kinds.push(kind);
                    }
                    bytes += size;
                }
                (kinds.join("+"), bytes)
            }
        };
        text_bytes += bytes;
        largest = largest.max(bytes);
        tail.push(format!("{:?}:{kinds}:{bytes}B", message.role).to_lowercase());
    }
    let tail: Vec<String> = tail.into_iter().rev().take(4).rev().collect();
    let tool_names: Vec<&str> = opts.tools.iter().map(|t| t.name.as_str()).take(60).collect();
    let tool_bytes: usize = opts.tools.iter().map(|t| t.description.len() + t.input_schema.to_string().len()).sum();
    format!(
        "model={} effort={} messages={} (user {users}, assistant {assistants}, system {systems}) \
         tool_calls={tool_calls} tool_results={tool_results} reasoning={reasoning} media={media} \
         text_bytes={text_bytes} largest_message_bytes={largest} system_bytes={} tools={} tool_bytes={tool_bytes} \
         tool_names=[{}] tail=[{}]",
        opts.model,
        opts.effort.as_deref().unwrap_or("default"),
        messages.len(),
        opts.system.as_ref().map_or(0, |s| s.len()),
        opts.tools.len(),
        tool_names.join(","),
        tail.join(" "),
    )
}

/// What kind of failure ended a stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamErrorKind {
    /// The provider has no capacity for the request (Anthropic 529).
    Overloaded,
    /// The account's rate limit answered the request.
    RateLimited,
    /// An internal failure on the provider's side.
    ServerError,
    /// The provider, or the runtime's own deadline, timed out.
    Timeout,
    /// The provider cut the reply for lack of capacity (`insufficient_system_resource`).
    CapacityCut,
    /// The provider's content filter ended the reply.
    ContentFilter,
    /// The model stopped before it finished: `pause_turn`,
    /// `model_context_window_exceeded`, or a stop reason this client does not
    /// know or did not receive. Holds the reason.
    Truncated(String),
    /// The credential was refused.
    Auth,
    /// The provider rejected the request.
    InvalidRequest,
    /// The prompt fills the model's context window. The same history fails the
    /// same way until it gets smaller.
    ContextFull,
    /// The account cannot pay for the request.
    Billing,
    /// The connection failed while the stream was open.
    Transport,
    /// The provider's events broke the wire contract: undecodable data, a
    /// repeated or unopened content block.
    Protocol,
    /// An error type this client does not know. Holds the provider's type name.
    Unknown(String),
}

impl StreamErrorKind {
    /// Whether the same request may succeed on another attempt.
    pub fn retry_disposition(&self) -> RetryDisposition {
        match self {
            Self::Overloaded
            | Self::RateLimited
            | Self::ServerError
            | Self::Timeout
            | Self::CapacityCut
            | Self::Transport => RetryDisposition::Transient,
            Self::ContentFilter
            | Self::Truncated(_)
            | Self::Auth
            | Self::InvalidRequest
            | Self::ContextFull
            | Self::Billing
            | Self::Protocol
            | Self::Unknown(_) => RetryDisposition::Permanent,
        }
    }

    /// Whether the provider declined the request on policy grounds: its
    /// content filter, or a refusal code a plan route names (`cyber_policy`).
    /// A refusal repeats for the same request, so it is logged with the
    /// request's shape ([`request_shape`]).
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::ContentFilter) || matches!(self, Self::Unknown(code) if REFUSAL_CODES.contains(&code.as_str()))
    }

    /// The name logs and error blocks lead with.
    pub fn label(&self) -> &str {
        match self {
            Self::Overloaded => "overloaded_error",
            Self::RateLimited => "rate_limit_error",
            Self::ServerError => "api_error",
            Self::Timeout => "timeout_error",
            Self::CapacityCut => "insufficient_system_resource",
            Self::ContentFilter => "content_filter",
            Self::Truncated(reason) | Self::Unknown(reason) => reason,
            Self::Auth => "authentication_error",
            Self::InvalidRequest => "invalid_request_error",
            Self::ContextFull => "context_length_exceeded",
            Self::Billing => "billing_error",
            Self::Transport => "transport",
            Self::Protocol => "protocol",
        }
    }
}

/// The failure that ended a stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamError {
    pub kind: StreamErrorKind,
    pub message: String,
    /// The provider's id for the failed request, when it sent one.
    pub request_id: Option<String>,
    /// What the failed call still spent, when the provider had reported it
    /// before the stream failed. `None` means no counts arrived.
    pub usage: Option<SpentUsage>,
    /// The transport ended (EOF or close) before any terminal event arrived,
    /// not the provider naming a stop reason or failure. Typed provenance so
    /// a provider reason string can never be mistaken for a transport end.
    #[serde(default)]
    pub transport_eof: bool,
}

/// Token counts a failed call reported before it failed. They are spend,
/// recorded the way a `Done` event's counts are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpentUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub extra: Option<UsageExtra>,
}

impl StreamError {
    pub fn new(kind: StreamErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), request_id: None, usage: None, transport_eof: false }
    }

    /// Mark this error as a transport that ended before any terminal event.
    pub fn with_transport_eof(mut self) -> Self {
        self.transport_eof = true;
        self
    }

    pub fn with_usage(mut self, usage: SpentUsage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_request_id(mut self, request_id: Option<String>) -> Self {
        self.request_id = request_id;
        self
    }
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.label(), self.message)?;
        if let Some(id) = &self.request_id {
            write!(f, " (request_id: {id})")?;
        }
        Ok(())
    }
}

impl StreamEvent {
    pub fn is_delta(&self) -> bool {
        matches!(self, Self::ThinkingDelta(_) | Self::TextDelta(_))
    }
    pub fn is_start(&self) -> bool {
        matches!(self, Self::ThinkingStart | Self::TextStart)
    }
    pub fn is_end(&self) -> bool {
        matches!(self, Self::ThinkingEnd { .. } | Self::TextEnd)
    }
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Error(_))
    }
    pub fn as_delta(&self) -> Option<&str> {
        match self {
            Self::ThinkingDelta(s) | Self::TextDelta(s) => Some(s),
            _ => None,
        }
    }
}

/// Shared knobs applied to every provider stream request (`cache_breakpoints` is
/// honored by Claude and Alibaba, ignored elsewhere).
#[derive(Debug, Clone)]
pub struct BuildOpts {
    pub model: String,
    pub system: Option<String>,
    /// `None` for backends that send no output limit.
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    /// Dropped alongside `temperature` on Anthropic when thinking is enabled.
    pub top_p: Option<f64>,
    /// Passthrough provider effort token (no local allowlist; provider validates).
    pub effort: Option<String>,
    /// Anthropic budget-tier thinking tokens (`thinking_style == "budget"`).
    pub thinking_budget: Option<u64>,
    /// `"auto"` | `"adaptive"` | `"budget"` | `"off"` (validated on Claude/Alibaba; ignored elsewhere).
    pub thinking_style: Option<String>,
    /// ChatGPT plan route answer length (`low` | `medium` | `high`).
    pub verbosity: Option<String>,
    /// ChatGPT plan route reasoning summary (`none` | `auto` | `concise` | `detailed`).
    pub reasoning_summary: Option<String>,
    /// Responses assistant `phase`: `on` also derives one where the server
    /// recorded none, `off` sends none, unset replays the recorded ones.
    pub replay_phase: Option<String>,
    /// Count of messages already present before this turn's first inference.
    /// Standalone callers can leave the boundary unknown.
    pub history_len: Option<usize>,
    /// VFS path of a decision program (`council` backend only; refused elsewhere).
    pub decide: Option<String>,
    /// Mount table used to read `decide`.
    pub vfs: Option<std::sync::Arc<crate::vfs::MountTable>>,
    pub ride_vibe: bool,
    pub live_council: Option<std::sync::Arc<LiveCouncilStats>>,
    pub tools: Vec<ToolDefinition>,
    /// Hosted tools the provider runs inside its reply (docs/hosted-tools.md).
    /// Only a provider that runs them accepts a request offering any.
    pub hosted: Vec<HostedToolSpec>,
    pub cache_breakpoints: Vec<CacheTarget>,
    /// Ordered steering controls (`council` backends declaring `control_vectors` only; refused elsewhere).
    pub controls: Vec<nagaya_api::control::Control>,
    /// Request sensor trace (`None` outside a turn). `Arc` keeps `BuildOpts` small on stream futures.
    pub trace: Option<std::sync::Arc<crate::llm::request_dump::RequestTrace>>,
    /// The context a request outside a turn is made for: gateway headers
    /// only ([`crate::llm::session`]). A trace, when set, wins.
    pub origin: Option<crate::llm::session::Origin>,
}

impl BuildOpts {
    /// A request for `model` that may produce `max_tokens` tokens. The caller
    /// supplies the limit: the binding's slot for a turn, or the slot a
    /// one-shot prompt runs on.
    pub fn new(model: impl Into<String>, max_tokens: u64) -> Self {
        Self::with_output_limit(model, Some(max_tokens))
    }

    pub(crate) fn with_output_limit(model: impl Into<String>, max_tokens: Option<u64>) -> Self {
        Self {
            model: model.into(),
            system: None,
            max_tokens,
            temperature: None,
            top_p: None,
            effort: None,
            thinking_budget: None,
            thinking_style: None,
            verbosity: None,
            reasoning_summary: None, replay_phase: None, history_len: None,
            decide: None,
            vfs: None,
            ride_vibe: true,
            live_council: None,
            tools: Vec::new(),
            hosted: Vec::new(),
            cache_breakpoints: Vec::new(),
            controls: Vec::new(),
            trace: None,
            origin: None,
        }
    }

    pub fn with_trace(mut self, trace: crate::llm::request_dump::RequestTrace) -> Self {
        self.trace = Some(std::sync::Arc::new(trace));
        self
    }

    pub fn with_origin(mut self, origin: crate::llm::session::Origin) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub(crate) fn required_max_tokens(&self) -> super::LlmResult<u64> {
        self.max_tokens.ok_or_else(|| {
            super::LlmError::InvalidRequest(format!("model {} requires max_tokens", self.model))
        })
    }

    pub fn with_temperature(mut self, temperature: f64) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_top_p(mut self, top_p: f64) -> Self {
        self.top_p = Some(top_p);
        self
    }

    pub fn with_effort(mut self, effort: impl Into<String>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    pub fn with_verbosity(mut self, verbosity: impl Into<String>) -> Self {
        self.verbosity = Some(verbosity.into());
        self
    }

    pub fn with_reasoning_summary(mut self, summary: impl Into<String>) -> Self {
        self.reasoning_summary = Some(summary.into());
        self
    }

    pub fn with_replay_phase(mut self, replay_phase: impl Into<String>) -> Self {
        self.replay_phase = Some(replay_phase.into());
        self
    }

    pub fn with_thinking_budget(mut self, thinking_budget: u64) -> Self {
        self.thinking_budget = Some(thinking_budget);
        self
    }

    pub fn with_thinking_style(mut self, thinking_style: impl Into<String>) -> Self {
        self.thinking_style = Some(thinking_style.into());
        self
    }

    pub fn with_decide(mut self, decide: impl Into<String>) -> Self {
        self.decide = Some(decide.into());
        self
    }

    pub fn with_vfs(mut self, vfs: std::sync::Arc<crate::vfs::MountTable>) -> Self {
        self.vfs = Some(vfs);
        self
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_cache_breakpoints(mut self, breakpoints: Vec<CacheTarget>) -> Self {
        self.cache_breakpoints = breakpoints;
        self
    }

    pub fn with_controls(mut self, controls: Vec<nagaya_api::control::Control>) -> Self {
        self.controls = controls;
        self
    }

    pub fn with_ride_vibe(mut self, ride: bool) -> Self {
        self.ride_vibe = ride;
        self
    }

    pub fn with_live_council(mut self, live: std::sync::Arc<LiveCouncilStats>) -> Self {
        self.live_council = Some(live);
        self
    }
}

/// Put a binding slot's optional parameters on a request. An unset
/// parameter stays unset, so the request omits it. `max_tokens` is not a
/// tunable here: [`BuildOpts::new`] takes it from the caller.
pub fn apply_tunables(mut opts: BuildOpts, tunables: &SlotTunables) -> BuildOpts {
    opts.temperature = tunables.temperature;
    opts.top_p = tunables.top_p;
    opts.effort = tunables.effort.clone();
    opts.thinking_budget = tunables.thinking_budget;
    opts.thinking_style = tunables.thinking_style.clone();
    opts.verbosity = tunables.verbosity.clone();
    opts.reasoning_summary = tunables.reasoning_summary.clone();
    opts.replay_phase = tunables.replay_phase.clone();
    opts.decide = tunables.decide.clone();
    opts.hosted = tunables.hosted.clone();
    opts
}

/// A hosted tool a request offers its provider, which runs it inside the
/// reply (docs/hosted-tools.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedToolSpec {
    /// The tool's name on the wire, which its calls carry (`web_search`).
    pub name: String,
    /// The provider's versioned tool type (`web_search_20250305`).
    pub wire_type: String,
    /// The most calls the provider may make for one request; `None` leaves
    /// it to the provider.
    pub max_uses: Option<u32>,
    /// Hosts the tool may reach; empty allows every host not blocked.
    pub allowed_domains: Vec<String>,
    /// Hosts the tool may not reach.
    pub blocked_domains: Vec<String>,
}

/// Claude/Alibaba prompt-cache breakpoint target (Anthropic allows up to 4 per request).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheTarget {
    Tools(CacheTtl),
    System(CacheTtl),
    /// Cache through the 0-based message index.
    MessageIndex(usize, CacheTtl),
}

impl CacheTarget {
    pub fn ttl(&self) -> CacheTtl {
        match self {
            Self::Tools(ttl) | Self::System(ttl) | Self::MessageIndex(_, ttl) => *ttl,
        }
    }
}

/// Prompt-cache TTL (`Ephemeral` = 5 min, `Extended` = 1 hr).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheTtl {
    #[default]
    Ephemeral,
    Extended,
}

impl CacheTtl {
    pub fn as_secs(&self) -> i64 {
        match self {
            Self::Ephemeral => 300,
            Self::Extended => 3600,
        }
    }
}

/// Longest TTL among `breakpoints` in seconds (call only on providers that honor them).
pub fn longest_cache_ttl_secs(breakpoints: &[CacheTarget]) -> i64 {
    breakpoints.iter().map(|b| b.ttl().as_secs()).max().unwrap_or(0)
}

/// Token usage from a completed stream.
#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub extra: Option<UsageExtra>,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

/// Typed provider-specific usage extension.
///
/// Rides on [`StreamEvent::Done`] (which is serde-serialized over the
/// wire), so each variant must round-trip; they hold integers and strings
/// only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageExtra {
    Claude(ClaudeUsageExtra),
    /// Any OpenAI-compatible chat-completions provider (DeepSeek, a local
    /// lemonade/llama.cpp server, Ollama, OpenAI itself). DeepSeek populates
    /// the cache split + reasoning tokens; leaner servers leave them zero.
    OpenAiCompat(OpenAiCompatUsageExtra),
    /// A nagaya server (`llm/council/`).
    Council(CouncilUsageExtra),
    /// Google Gemini API (`llm/gemini/`).
    Gemini(GeminiUsageExtra),
}

impl UsageExtra {
    /// Hosted tool calls this call ran, by tool, that bill per call.
    pub fn hosted_tool_uses(&self) -> Vec<(&str, u64)> {
        match self {
            Self::Claude(claude) => claude.server_tool_use.iter().map(|(tool, &n)| (tool.as_str(), n)).collect(),
            Self::OpenAiCompat(compat) => compat.hosted_tool_uses.iter().map(|(tool, &n)| (tool.as_str(), n)).collect(),
            Self::Gemini(gemini) => gemini.hosted_tool_uses.iter().map(|(tool, &n)| (tool.as_str(), n)).collect(),
            Self::Council(_) => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeUsageExtra {
    pub cache_read_input_tokens: u64,
    /// Every cache write, whatever its TTL.
    pub cache_creation_input_tokens: u64,
    /// The part of `cache_creation_input_tokens` written with the 1-hour TTL,
    /// billed at twice the base input price. The rest is the 5-minute write,
    /// billed at 1.25 times. 0 when the API reported no split.
    #[serde(default)]
    pub cache_creation_1h_input_tokens: u64,
    /// Hosted tool calls the API ran and bills per call, by tool name
    /// (`web_search`), from `usage.server_tool_use`.
    #[serde(default)]
    pub server_tool_use: std::collections::BTreeMap<String, u64>,
}

/// Usage extras for OpenAI-compatible chat-completions providers.
///
/// DeepSeek caches the prompt prefix automatically (no `cache_control`
/// knob), reporting the split in `usage`; OpenAI reports only the cached
/// prefix, and the miss is the prompt less that prefix. `reasoning_tokens` counts the
/// chain-of-thought tokens billed as output on thinking-mode turns. Local
/// servers (lemonade/llama.cpp, Ollama) that don't report a cache split
/// leave these zero — the field carrier is shared, not the guarantee.
/// `prompt_cache_write_tokens` is the prompt written to an explicit cache
/// (Alibaba), inside the prompt count like the hit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiCompatUsageExtra {
    pub prompt_cache_hit_tokens: u64,
    pub prompt_cache_miss_tokens: u64,
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub prompt_cache_write_tokens: u64,
    /// Calls each hosted tool made (`web_search`), from the Responses
    /// `tool_usage`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hosted_tool_uses: std::collections::BTreeMap<String, u64>,
}

/// Usage extras for a nagaya server. `kept` prompt tokens came from a
/// held snapshot and `fed` were prefilled for this call; both are inside
/// `input_tokens`. `first_token_ms` and `wall_ms` are whole milliseconds as
/// the provider saw them, queueing behind other GPU work included. `seed`,
/// when the server reports one, replays the reply under the same weights
/// (`model`, `weight_hash`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilUsageExtra {
    pub kept: u64,
    pub fed: u64,
    pub first_token_ms: u64,
    pub wall_ms: u64,
    pub seed: Option<u64>,
    pub model: String,
    pub weight_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vibe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tps_tenths: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_entropy_milli: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entropy_spark: Option<String>,
}

/// Usage extras for Google's Gemini API (`llm/gemini/`).
///
/// `input_tokens` (`promptTokenCount`) includes `cached_content_tokens`, so
/// pricing uses [`crate::pricing::InputStyle::IncludesCacheHit`].
/// `thoughts_tokens` are reasoning tokens billed as output alongside
/// `output_tokens`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeminiUsageExtra {
    pub cached_content_tokens: u64,
    pub thoughts_tokens: u64,
    #[serde(default)]
    pub tool_use_prompt_tokens: u64,
    /// Searches grounding ran (`web_search`), one per query.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hosted_tool_uses: std::collections::BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    /// Provider-specific reason that doesn't map cleanly onto the common
    /// set (e.g. Gemini's `SAFETY` or `RECITATION`).
    Provider(String),
}

impl FinishReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::MaxTokens => "max_tokens",
            Self::StopSequence => "stop_sequence",
            Self::Provider(s) => s.as_str(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_load_and_connection_failures_are_transient() {
        use StreamErrorKind::*;
        for kind in [Overloaded, RateLimited, ServerError, Timeout, CapacityCut, Transport] {
            assert_eq!(kind.retry_disposition(), RetryDisposition::Transient, "{kind:?}");
        }
        for kind in [
            ContentFilter, Truncated("pause_turn".into()), Auth, InvalidRequest, Billing, Protocol,
            Unknown("x".into()),
        ] {
            assert_eq!(kind.retry_disposition(), RetryDisposition::Permanent, "{kind:?}");
        }
    }

    /// A refusal is the provider declining the request on policy grounds, which
    /// no other failure kind is.
    #[test]
    fn a_policy_refusal_is_told_from_other_failures() {
        use StreamErrorKind::*;
        for refusal in [ContentFilter, Unknown("cyber_policy".into())] {
            assert!(refusal.is_refusal(), "{refusal:?}");
        }
        for other in [Overloaded, RateLimited, Auth, InvalidRequest, Billing, Protocol, Truncated("x".into()),
            Unknown("something_else".into())] {
            assert!(!other.is_refusal(), "{other:?}");
        }
    }

    /// The log line for a refused request says how much was sent and what
    /// shape it had, and never what it said.
    #[test]
    fn the_request_shape_counts_the_request_and_leaks_none_of_its_text() {
        use crate::llm::{ContentBlock, Message, ToolDefinition};
        let mut opts = BuildOpts::new("gpt-6.2-sol", 1000);
        opts.system = Some("SECRET-SYSTEM-TEXT".repeat(10));
        opts.tools = vec![ToolDefinition { name: "shell_write".into(), description: "SECRET-TOOL-DESCRIPTION".into(),
            input_schema: serde_json::json!({"type": "object"}) }];
        let messages = vec![
            Message::user("SECRET-USER-TEXT"),
            Message::with_tool_uses(Some("plan".into()), vec![ContentBlock::ToolUse {
                id: "c1".into(), name: "shell_write".into(), input: serde_json::json!({"command": "SECRET-COMMAND"}), signature: None }]),
            Message::tool_results(vec![ContentBlock::ToolResult { tool_use_id: "c1".into(), content: "SECRET-OUTPUT".repeat(50), is_error: false }]),
        ];
        let shape = request_shape(&opts, &messages);
        for expected in ["model=gpt-6.2-sol", "messages=3", "tool_calls=1", "tool_results=1", "tools=1", "shell_write"] {
            assert!(shape.contains(expected), "{expected} missing from: {shape}");
        }
        assert!(!shape.contains("SECRET"), "the shape must not carry request text: {shape}");
    }

    #[test]
    fn a_stream_error_displays_its_kind_and_message() {
        let error = StreamError::new(StreamErrorKind::Overloaded, "servers are busy");
        assert_eq!(error.to_string(), "overloaded_error: servers are busy");
        let error = StreamError::new(StreamErrorKind::Truncated("pause_turn".into()), "paused")
            .with_request_id(Some("req_1".into()));
        assert_eq!(error.to_string(), "pause_turn: paused (request_id: req_1)");
    }

    #[test]
    fn stream_event_is_delta() {
        assert!(StreamEvent::ThinkingDelta("x".into()).is_delta());
        assert!(StreamEvent::TextDelta("x".into()).is_delta());
        assert!(!StreamEvent::ThinkingStart.is_delta());
        assert!(!StreamEvent::TextStart.is_delta());
    }

    #[test]
    fn stream_event_is_terminal() {
        assert!(
            StreamEvent::Done {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None,
                extra: None,
            }
            .is_terminal()
        );
        assert!(StreamEvent::Error(StreamError::new(StreamErrorKind::Unknown("x".into()), "oops")).is_terminal());
        assert!(!StreamEvent::TextStart.is_terminal());
    }

    #[test]
    fn cache_ttl_as_secs_matches_anthropic_durations() {
        assert_eq!(CacheTtl::Ephemeral.as_secs(), 300);
        assert_eq!(CacheTtl::Extended.as_secs(), 3600);
    }

    #[test]
    fn longest_cache_ttl_secs_is_zero_with_no_breakpoints() {
        assert_eq!(longest_cache_ttl_secs(&[]), 0);
    }

    #[test]
    fn longest_cache_ttl_secs_picks_the_longest_of_mixed_ttls() {
        let breakpoints = vec![
            CacheTarget::Tools(CacheTtl::Ephemeral),
            CacheTarget::System(CacheTtl::Extended),
            CacheTarget::MessageIndex(3, CacheTtl::Ephemeral),
        ];
        assert_eq!(longest_cache_ttl_secs(&breakpoints), 3600);
    }

    #[test]
    fn longest_cache_ttl_secs_single_ephemeral_breakpoint() {
        let breakpoints = vec![CacheTarget::Tools(CacheTtl::Ephemeral)];
        assert_eq!(longest_cache_ttl_secs(&breakpoints), 300);
    }

    #[test]
    fn build_opts_builder() {
        let opts = BuildOpts::new("claude-haiku-4-5", 4096)
            .with_system("be helpful")
            .with_max_tokens(1024)
            .with_temperature(0.7);
        assert_eq!(opts.model, "claude-haiku-4-5");
        assert_eq!(opts.system.as_deref(), Some("be helpful"));
        assert_eq!(opts.max_tokens, Some(1024));
        assert_eq!(opts.temperature, Some(0.7));
        assert!(opts.tools.is_empty());
    }

    #[test]
    fn finish_reason_as_str() {
        assert_eq!(FinishReason::EndTurn.as_str(), "end_turn");
        assert_eq!(FinishReason::ToolUse.as_str(), "tool_use");
        assert_eq!(FinishReason::Provider("safety".into()).as_str(), "safety");
    }

    #[test]
    fn usage_total_sums_io() {
        let usage = Usage {
            input_tokens: 100,
            output_tokens: 50,
            extra: None,
        };
        assert_eq!(usage.total(), 150);
    }

    #[test]
    fn build_opts_new_defaults_new_tunables_to_none() {
        let opts = BuildOpts::new("m", 4096);
        assert_eq!(opts.top_p, None);
        assert_eq!(opts.effort, None);
        assert_eq!(opts.thinking_budget, None);
        assert_eq!(opts.thinking_style, None);
    }

    #[test]
    fn build_opts_tunable_builders_set_fields() {
        let opts = BuildOpts::new("m", 4096)
            .with_top_p(0.9)
            .with_effort("high")
            .with_thinking_budget(4096)
            .with_thinking_style("budget");
        assert_eq!(opts.top_p, Some(0.9));
        assert_eq!(opts.effort.as_deref(), Some("high"));
        assert_eq!(opts.thinking_budget, Some(4096));
        assert_eq!(opts.thinking_style.as_deref(), Some("budget"));
    }

    mod apply_tunables_tests {
        use super::*;
        use crate::llm::config::SlotTunables;

        fn tunables(max_tokens: Option<u64>) -> SlotTunables {
            SlotTunables {
                hosted: Vec::new(),
                max_tokens,
                temperature: Some(0.5),
                top_p: Some(0.8),
                effort: Some("low".into()),
                thinking_budget: Some(1000),
                thinking_style: Some("auto".into()),
                verbosity: Some("high".into()),
                reasoning_summary: Some("concise".into()),
                replay_phase: Some("on".into()),
                decide: None,
            }
        }

        #[test]
        fn every_optional_parameter_reaches_the_request() {
            let opts = apply_tunables(BuildOpts::new("m", 777), &tunables(Some(8000)));
            assert_eq!(opts.max_tokens, Some(777), "max_tokens comes from the caller, not the tunables");
            assert_eq!(opts.temperature, Some(0.5));
            assert_eq!(opts.top_p, Some(0.8));
            assert_eq!(opts.effort.as_deref(), Some("low"));
            assert_eq!(opts.thinking_budget, Some(1000));
            assert_eq!(opts.thinking_style.as_deref(), Some("auto"));
            assert_eq!(opts.verbosity.as_deref(), Some("high"));
            assert_eq!(opts.reasoning_summary.as_deref(), Some("concise"));
            assert_eq!(opts.replay_phase.as_deref(), Some("on"));
        }

        #[test]
        fn an_unset_parameter_is_omitted() {
            let opts = apply_tunables(
                BuildOpts::new("m", 100).with_effort("high"),
                &SlotTunables::default(),
            );
            assert_eq!(opts.effort, None, "an unset effort clears what was there");
            assert_eq!(opts.temperature, None);
            assert_eq!(opts.top_p, None);
            assert_eq!(opts.thinking_budget, None);
            assert_eq!(opts.thinking_style, None);
        }
    }
}
