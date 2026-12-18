//! Minimal data contracts between the TUI console views, local bootstrap, and
//! authenticated kernel console-assist state.
//!
//! Kept independent as pure data types and a single adapter trait until the
//! kernel/RPC and bootstrap crates settle their concrete types.

use kaijutsu_types::ContextId;

/// The six shared console lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsolePhase {
    /// Pre-connection local setup and entry surface.
    LocalWelcome,
    /// Connected to a kernel console without active model assistance.
    ConnectedUnassisted,
    /// Connected to an authenticated console with an active assistant ready.
    AssistedIdle,
    /// An explicit person-submitted console turn is in flight.
    Responding,
    /// One proposed configuration action awaits an explicit one-shot decision.
    WaitingForOneDecision,
    /// The person stopped an active turn; pending continuation is cleared.
    Stopped,
}

/// Summary read by the library entry seam before opening the screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WelcomeStatusSummary {
    pub has_verified_identity: bool,
    pub ambiguous_identity: bool,
}

/// Local home / bootstrap state reported before connecting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeBootstrapState {
    /// Empty temporary or brand-new home with no SSH identity yet.
    Empty,
    /// Saved local identity and kernel pin exist and can be resumed.
    Resumable {
        saved_label: String,
        last_context_label: String,
    },
    /// Partial local setup with explicit missing steps.
    Incomplete { missing_steps: Vec<String> },
    /// Multiple candidate identities or conflicting local state.
    AmbiguousIdentity { candidates: Vec<String> },
}

/// Primary actions offered on the local welcome surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WelcomeAction {
    StartHere,
    Connect,
    Resume,
}

impl WelcomeAction {
    pub const ALL: [Self; 3] = [Self::StartHere, Self::Connect, Self::Resume];

    pub fn label(self) -> &'static str {
        match self {
            Self::StartHere => "Start here",
            Self::Connect => "Connect",
            Self::Resume => "Resume",
        }
    }

    pub fn short_hint(self) -> &'static str {
        match self {
            Self::StartHere => "create local identity, pin kernel, open console",
            Self::Connect => "connect to an existing kernel host",
            Self::Resume => "reopen saved local console state",
        }
    }
}

/// Identity option shown on the welcome surface. Never carries private key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityOption {
    /// Recommended: generate and use a dedicated local Kaijutsu key.
    DedicatedLocal { key_path_hint: String, recommended: bool },
    /// Optional: reuse an existing public SSH identity.
    ExistingPublic { label: String, fingerprint_short: String },
}

impl IdentityOption {
    pub fn display_label(&self) -> String {
        match self {
            Self::DedicatedLocal { key_path_hint, recommended } => {
                if *recommended {
                    format!("Dedicated local key (recommended) · {key_path_hint}")
                } else {
                    format!("Dedicated local key · {key_path_hint}")
                }
            }
            Self::ExistingPublic { label, fingerprint_short } => {
                format!("Existing public identity · {label} ({fingerprint_short})")
            }
        }
    }
}

/// Non-blocking key hygiene guidance shown on the welcome surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyGuidance {
    pub user_key_sufficient: bool,
    pub mcp_keys_note: String,
}

impl Default for KeyGuidance {
    fn default() -> Self {
        Self {
            user_key_sufficient: true,
            mcp_keys_note: "Your user key is sufficient; separate keys are strongly encouraged for MCP clients.".to_string(),
        }
    }
}

/// Kernel host-key pin state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelPinStatus {
    UnpinnedLocal,
    Pinned { host: String, fingerprint_short: String },
    Mismatch { host: String, expected_short: String, observed_short: String },
}

/// Model or provider reference selectable before connecting.
///
/// Carries only non-secret references or labels — never API keys or tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelOption {
    /// Detected credential reference (for example, an environment variable or
    /// local auth profile name, never the secret itself).
    DetectedProviderRef {
        id: String,
        label: String,
        reference: String,
    },
    /// Interactive sign-in flow handled outside chat.
    SignIn { provider: String, label: String },
    /// Local OpenAI-compatible or Ollama endpoint.
    LocalEndpoint { label: String, endpoint: String },
    /// Explicit unassisted mode: keep a usable local setup view and `Ctrl+Z` shell.
    NoModel,
}

impl ModelOption {
    pub fn display_label(&self) -> String {
        match self {
            Self::DetectedProviderRef { label, reference, .. } => {
                format!("{label} ({reference})")
            }
            Self::SignIn { label, .. } => format!("Sign in · {label}"),
            Self::LocalEndpoint { label, endpoint } => format!("Local · {label} ({endpoint})"),
            Self::NoModel => "No model (local setup & Ctrl-Z shell only)".to_string(),
        }
    }
}

/// Pure snapshot supplied to the local welcome surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeSnapshot {
    pub home_state: HomeBootstrapState,
    pub default_action: WelcomeAction,
    pub can_resume: bool,
    pub connect_host: String,
    pub connect_port: u16,
    pub identities: Vec<IdentityOption>,
    pub key_guidance: KeyGuidance,
    pub kernel_pin: KernelPinStatus,
    pub models: Vec<ModelOption>,
    pub warnings: Vec<String>,
}

/// Explicit choice submitted from the local welcome surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeRequest {
    pub action: WelcomeAction,
    pub identity: IdentityOption,
    pub model: ModelOption,
    pub host: String,
    pub port: u16,
}

/// Why assisted compose is unavailable; the console guides safely instead of
/// falling back to shell execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuidanceReason {
    /// Connected kernel cannot enforce assisted console mode (fail closed).
    OldKernel { detected: Option<String> },
    /// Selected backend or provider is not supported for assisted mode.
    UnsupportedBackend { backend: String },
    /// No model configured or selected.
    MissingModel,
    /// Identity could not be uniquely resolved.
    AmbiguousIdentity { detail: String },
    /// Person chose unassisted mode explicitly.
    UnassistedSelected,
    /// Not yet connected to a kernel.
    NotConnected,
}

impl GuidanceReason {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::OldKernel { .. } => "OLD KERNEL",
            Self::UnsupportedBackend { .. } => "UNSUPPORTED BACKEND",
            Self::MissingModel => "NO MODEL",
            Self::AmbiguousIdentity { .. } => "AMBIGUOUS IDENTITY",
            Self::UnassistedSelected => "UNASSISTED",
            Self::NotConnected => "LOCAL SETUP",
        }
    }

    pub fn guidance_line(&self) -> String {
        match self {
            Self::OldKernel { detected } => {
                let ver = detected.as_deref().unwrap_or("older protocol");
                format!(
                    "Connected kernel ({ver}) cannot enforce assisted mode. Assisted compose stays off; press Ctrl-Z for the explicit human shell."
                )
            }
            Self::UnsupportedBackend { backend } => format!(
                "Backend '{backend}' is not supported for console assistance. Text entered here will not run as shell; press Ctrl-Z for human shell or adjust model setup."
            ),
            Self::MissingModel => {
                "No model selected. Ordinary compose will not run shell commands; press Ctrl-Z for the explicit human shell or return to setup to pick a model.".to_string()
            }
            Self::AmbiguousIdentity { detail } => format!(
                "Identity is ambiguous ({detail}). Choose a dedicated local key or explicit public identity before enabling assistance; press Ctrl-Z for local shell if connected."
            ),
            Self::UnassistedSelected => {
                "Running unassisted by choice. Compose does not execute shell; press Ctrl-Z for the explicit human shell.".to_string()
            }
            Self::NotConnected => {
                "Not connected to a kernel. Complete local setup first.".to_string()
            }
        }
    }
}

/// Authenticated kernel-side console assistance capability.
///
/// Only the kernel can supply [`AssistCapability::Ready`]; model text and
/// client guesses can never promote an unassisted or old-kernel console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistCapability {
    Ready {
        /// Welcoming stance display label (still the person's console, not a
        /// separate identity).
        stance_label: String,
        provider: String,
        model: String,
        effort: Option<String>,
    },
    Unavailable(GuidanceReason),
}

impl AssistCapability {
    pub fn active_model_label(&self) -> Option<String> {
        match self {
            Self::Ready { provider, model, effort, .. } => Some(match effort {
                Some(e) if !e.is_empty() => format!("{provider}/{model} ({e})"),
                _ => format!("{provider}/{model}"),
            }),
            Self::Unavailable(_) => None,
        }
    }
}

/// A single proposed configuration action awaiting one-shot person review.
///
/// Structurally carries no standing-rule or remember options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneShotProposal {
    pub request_id: String,
    pub action_kind: String,
    pub target: String,
    pub summary: String,
    pub exact_action: String,
}

/// The only two verdicts a console one-shot proposal accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneShotVerdict {
    AllowOnce,
    Deny,
}

/// Visible result of a decided or stopped console action.
///
/// After landing, the console shows this result and rests in idle without
/// triggering automatic follow-up inference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    AllowedOnce {
        request_id: String,
        summary: String,
        detail: String,
    },
    Denied {
        request_id: String,
        summary: String,
    },
    Stopped {
        summary: String,
        invalidated_pending: bool,
    },
}

/// Explicit invitation to leave the console and enter a collaborator's
/// ordinary context. Accepting requires an explicit person action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffInvite {
    pub context_id: ContextId,
    pub context_label: String,
    pub character_name: String,
    pub summary: String,
}

/// Authenticated kernel snapshot of the connected console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedConsoleState {
    pub console_label: String,
    pub person_name: String,
    pub kernel_pin: KernelPinStatus,
    pub capability: AssistCapability,
    pub phase: ConsolePhase,
    pub pending_proposal: Option<OneShotProposal>,
    pub last_outcome: Option<ActionOutcome>,
    pub handoff: Option<HandoffInvite>,
    pub greeting: Option<String>,
}

/// Outcome of submitting a choice from the local welcome surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WelcomeResult {
    /// Connected to the console (either assisted or unassisted per kernel state).
    Connected(AuthenticatedConsoleState),
    /// Stay on local welcome with updated guidance (for example, pin mismatch or
    /// ambiguous identity).
    StayLocal {
        reason: GuidanceReason,
        updated: WelcomeSnapshot,
    },
}

/// State of the explicit `Ctrl+Z` human shell surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSessionState {
    pub cwd: String,
    pub last_exit_code: i32,
    pub lines: Vec<String>,
}

/// Ordinary (non-console) context reached after an explicit handoff.
///
/// Once switched, console-specific assist chrome disappears and the regular
/// context behaves unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegularContextView {
    pub context_id: ContextId,
    pub label: String,
    pub performer: String,
    pub is_console: bool,
    pub lines: Vec<String>,
}

/// Kernel-originated events folded into [`crate::console::ConsoleSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleEvent {
    /// Authoritative console state refresh from the authenticated kernel.
    KernelState(AuthenticatedConsoleState),
    /// Display-only assistant text. Never changes phase, approves an action,
    /// executes shell, or switches contexts.
    AssistantText(String),
    /// Kernel opened a one-shot proposal for review.
    ProposalRaised(OneShotProposal),
    /// Kernel settled a proposal and returned the console to idle.
    ActionSettled(ActionOutcome),
    /// Kernel finished a text-only assisted turn and returned to idle.
    TurnCompleted,
    /// Kernel confirmed stop and cleared any pending continuation.
    TurnStopped(ActionOutcome),
    /// Kernel surfaced a newly created collaborator context for explicit handoff.
    HandoffOffered(HandoffInvite),
}

/// Seam implemented by the deterministic test fixture today and by the
/// kernel/bootstrap integration adapter once A and C settle their interfaces.
pub trait ConsoleAdapter {
    fn welcome_snapshot(&self) -> WelcomeSnapshot;

    fn apply_welcome(&mut self, request: WelcomeRequest) -> WelcomeResult;

    /// Submit ordinary compose text as an explicit person-initiated assisted
    /// turn. Never executes shell commands.
    fn submit_assisted(&mut self, text: &str) -> Result<Vec<ConsoleEvent>, GuidanceReason>;

    /// Answer a pending one-shot proposal. Only AllowOnce or Deny exists.
    fn decide_one_shot(
        &mut self,
        request_id: &str,
        verdict: OneShotVerdict,
    ) -> Result<Vec<ConsoleEvent>, String>;

    /// Stop an active assisted turn or invalidate a held continuation.
    fn stop_assisted(&mut self) -> Result<Vec<ConsoleEvent>, String>;

    /// Open the explicit `Ctrl+Z` human shell (works with no model and during a hold).
    fn open_human_shell(&mut self) -> Result<ShellSessionState, String>;

    /// Execute one explicit human shell command inside the `Ctrl+Z` surface.
    fn run_human_shell(&mut self, command: &str) -> Result<ShellSessionState, String>;

    /// Close the `Ctrl+Z` human shell and return to the console.
    fn close_human_shell(&mut self);

    /// Explicitly switch out of the console into a regular context.
    fn enter_regular_context(&mut self, context_id: ContextId) -> Result<RegularContextView, String>;
}
