//! Minimal data contracts between the TUI console views, local bootstrap (C2),
//! and authenticated kernel console-assist state (Lane A Revision 3).
//!
//! Kept independent as pure local types and an adapter trait until live wire
//! and bootstrap adapters are agreed.

use kaijutsu_types::ContextId;

/// The six shared console lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsolePhase {
    /// Pre-connection local setup, step review, and entry surface.
    LocalWelcome,
    /// Connected to a kernel console without active model assistance.
    ConnectedUnassisted,
    /// Connected to an authenticated console with an active assistant ready.
    AssistedIdle,
    /// An explicit person-submitted console turn is in flight.
    Responding,
    /// One kernel-typed configuration proposal awaits a one-shot decision.
    WaitingForOneDecision,
    /// The person stopped an active turn; pending continuation is cleared.
    Stopped,
}

/// Per-key role per Lane A and C2 (`User | SpecializedMcp | Kaishd | Unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyRole {
    User,
    SpecializedMcp,
    Kaishd,
    #[default]
    Unknown,
}

impl KeyRole {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::SpecializedMcp => "SpecializedMcp",
            Self::Kaishd => "Kaishd",
            Self::Unknown => "Unknown",
        }
    }
}

/// C2 local bootstrap steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapStep {
    Pin,
    Identity,
    Root,
    Model,
    Roster,
}

impl BootstrapStep {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pin => "Pin",
            Self::Identity => "Identity",
            Self::Root => "Root",
            Self::Model => "Model",
            Self::Roster => "Roster",
        }
    }
}

/// Per-step status reported by C2 bootstrap inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapStepState {
    Pending,
    Complete,
    NoModel,
    Blocked(String),
}

impl BootstrapStepState {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Complete => "Complete",
            Self::NoModel => "NoModel",
            Self::Blocked(_) => "Blocked",
        }
    }
}

/// Concrete local bootstrap actions proposed by C2 for per-step review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapAction {
    PinHost,
    RecordIdentity,
    EnsureRoot,
    ConfigureBackend,
    EnsureMinimumRoster,
}

impl BootstrapAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::PinHost => "PinHost",
            Self::RecordIdentity => "RecordIdentity",
            Self::EnsureRoot => "EnsureRoot",
            Self::ConfigureBackend => "ConfigureBackend",
            Self::EnsureMinimumRoster => "EnsureMinimumRoster",
        }
    }
}

/// Overall local bootstrap readiness reported by C2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapReadiness {
    NeedsSetup,
    ReadyNoModel,
    Ready,
}

impl BootstrapReadiness {
    pub fn badge(self) -> &'static str {
        match self {
            Self::NeedsSetup => "NEEDS SETUP",
            Self::ReadyNoModel => "READY (NO MODEL)",
            Self::Ready => "READY",
        }
    }
}

/// C2 local bootstrap status snapshot (pure offline facts, no secret bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapStatus {
    /// Monotonic local state revision used to detect and reject stale step applies.
    pub plan_revision: u64,
    pub host_pin: Option<String>,
    pub identity_fingerprint: Option<String>,
    pub identity_principal: Option<String>,
    pub identity_role: KeyRole,
    pub root: Option<String>,
    pub roster: Option<String>,
    /// `None` represents explicit no-model state.
    pub model: Option<String>,
    pub steps: Vec<(BootstrapStep, BootstrapStepState)>,
    pub blockers: Vec<String>,
    pub readiness: BootstrapReadiness,
}

/// One local setup step proposed by C2 for explicit offline review.
///
/// Strictly distinct from authenticated kernel [`OneShotProposal`] approvals:
/// reviewing and applying local setup steps stays in [`ConsolePhase::LocalWelcome`]
/// and never invents kernel authentication or model assistance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSetupStepProposal {
    pub plan_revision: u64,
    pub step: BootstrapStep,
    pub action: BootstrapAction,
    pub target: String,
    pub proposed_effect: String,
    pub step_index: usize,
    pub total_steps: usize,
}

/// Planned sequence of local setup steps returned by C2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSetupPlan {
    pub plan_revision: u64,
    pub status: BootstrapStatus,
    pub steps: Vec<LocalSetupStepProposal>,
}

/// Typed error from planning or applying a local setup step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupStepError {
    /// Local bootstrap state changed underneath the reviewed plan.
    Stale {
        expected_revision: u64,
        actual_revision: u64,
        reason: String,
    },
    /// Step cannot proceed due to an explicit local blocker.
    Blocked(String),
    Other(String),
}

impl std::fmt::Display for SetupStepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stale {
                expected_revision,
                actual_revision,
                reason,
            } => write!(
                f,
                "stale local setup plan (reviewed r{expected_revision}, current r{actual_revision}): {reason}"
            ),
            Self::Blocked(msg) => write!(f, "local setup step blocked: {msg}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

/// Outcome of affirmatively applying one local setup step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupStepApplied {
    pub applied_action: BootstrapAction,
    pub summary: String,
    pub updated_status: BootstrapStatus,
    pub updated_welcome: WelcomeSnapshot,
    pub next_step: Option<LocalSetupStepProposal>,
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
            Self::StartHere => "review local setup steps or open console",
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
    /// Detected credential reference (never the secret itself).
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
    /// Optional C2 local bootstrap status enabling the per-step offline review channel.
    pub bootstrap: Option<BootstrapStatus>,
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
    /// `consoleAssistStatus` returned unimplemented on an older kernel (fail closed).
    OldKernel { detected: Option<String> },
    /// No model configured or selected (`unavailable(no_model)`).
    MissingModel,
    /// Authenticated key is `SpecializedMcp` or `Unknown` rather than a `User`-role key (`not_user_key`).
    NotUserKey { key_role: String },
    /// Authenticated principal is not the console's owner (`not_owner`).
    NotOwner,
    /// Console assistance is not configured on this kernel (`not_configured`).
    NotConfigured,
    /// Client could not decode a future/unknown console-assist union or enum variant (`unavailable(unknown)`).
    UnknownProtocol { detail: String },
    /// Selected backend or provider is not supported for assisted mode.
    UnsupportedBackend { backend: String },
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
            Self::MissingModel => "NO MODEL",
            Self::NotUserKey { .. } => "NOT USER KEY",
            Self::NotOwner => "NOT OWNER",
            Self::NotConfigured => "NOT CONFIGURED",
            Self::UnknownProtocol { .. } => "UNAVAILABLE (UNKNOWN)",
            Self::UnsupportedBackend { .. } => "UNSUPPORTED BACKEND",
            Self::AmbiguousIdentity { .. } => "AMBIGUOUS IDENTITY",
            Self::UnassistedSelected => "UNASSISTED",
            Self::NotConnected => "LOCAL SETUP",
        }
    }

    pub fn guidance_line(&self) -> String {
        match self {
            Self::OldKernel { detected } => {
                let ver = detected.as_deref().unwrap_or("consoleAssistStatus unimplemented");
                format!(
                    "Connected kernel ({ver}) cannot enforce assisted mode. Assisted compose stays off; press Ctrl-Z for the explicit human shell."
                )
            }
            Self::MissingModel => {
                "No model selected. Ordinary compose will not run shell commands; press Ctrl-Z for the explicit human shell or return to setup to pick a model.".to_string()
            }
            Self::NotUserKey { key_role } => format!(
                "This connection uses a '{key_role}' key, not a User-role console key. Assisted submit and decisions stay disabled; reconnect with your User key or press Ctrl-Z for human shell."
            ),
            Self::NotOwner => {
                "This connection is not authenticated as the console owner. Assisted submit and decisions stay disabled; press Ctrl-Z for human shell if permitted."
                    .to_string()
            }
            Self::NotConfigured => {
                "Console assistance is not configured on this kernel. Text entered here will not run as shell; press Ctrl-Z for the explicit human shell.".to_string()
            }
            Self::UnknownProtocol { detail } => format!(
                "Kernel returned an unrecognized console-assist state ({detail}). Failing closed with assistance disabled; compose will not run as shell — press Ctrl-Z for human shell."
            ),
            Self::UnsupportedBackend { backend } => format!(
                "Backend '{backend}' is not supported for console assistance. Text entered here will not run as shell; press Ctrl-Z for human shell or adjust model setup."
            ),
            Self::AmbiguousIdentity { detail } => format!(
                "Identity is ambiguous ({detail}). Choose a dedicated local key or explicit public identity before enabling assistance; press Ctrl-Z for local shell if connected."
            ),
            Self::UnassistedSelected => {
                "Running unassisted by choice. Compose does not execute shell; press Ctrl-Z for the explicit human shell.".to_string()
            }
            Self::NotConnected => {
                "Not connected to a kernel. Human shell requires a kernel connection; complete local setup first.".to_string()
            }
        }
    }
}

/// Authenticated kernel-side console assistance capability.
///
/// Only the authenticated kernel answer from `consoleAssistStatus` can supply
/// [`AssistCapability::Ready`]; never infer support from wire version, labels,
/// context names, local bootstrap steps, or model text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistCapability {
    Ready {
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

/// Kernel-typed operation carried inside [`OneShotProposal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalOp {
    CreateCollaborator {
        label: String,
        template: String,
    },
}

impl ProposalOp {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::CreateCollaborator { .. } => "create_collaborator",
        }
    }

    pub fn target_label(&self) -> &str {
        match self {
            Self::CreateCollaborator { label, .. } => label,
        }
    }

    pub fn template_name(&self) -> &str {
        match self {
            Self::CreateCollaborator { template, .. } => template,
        }
    }
}

/// Dedicated typed proposal from the kernel (`awaitingDecision(Proposal)`).
///
/// Contains ONLY kernel-trusted fields: never model-authored confirmation text,
/// and structurally carries no standing-rule or remember options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneShotProposal {
    pub ask_id: String,
    pub epoch: u64,
    pub op: ProposalOp,
    pub effect: String,
    pub undo_hint: String,
}

/// The only two verdicts `consoleAssistDecide(askId, allow | deny)` accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneShotVerdict {
    AllowOnce,
    Deny,
}

/// Outcome of a settled one-shot proposal (`result { askId, outcome, detail }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Done,
    Failed,
    Unknown,
    Denied,
}

impl RunOutcome {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Done => "ALLOWED · DONE",
            Self::Failed => "ALLOWED · FAILED",
            Self::Unknown => "ALLOWED · UNKNOWN",
            Self::Denied => "DENIED",
        }
    }
}

/// Receipt returned by `consoleAssistStop(consoleCtx)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedReceipt {
    pub epoch: u64,
    pub abandoned_ask_ids: Vec<String>,
    pub turn_cancelled: bool,
}

/// Typed refusal returned by `consoleAssistDecide`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecideError {
    Stale { ask_id: String, reason: String },
    NotUserKey { key_role: String },
    Other(String),
}

impl std::fmt::Display for DecideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stale { ask_id, reason } => {
                write!(f, "refused(stale) for {ask_id}: {reason}")
            }
            Self::NotUserKey { key_role } => {
                write!(f, "refused(not_user_key): key role '{key_role}' cannot decide assist proposals")
            }
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

/// Visible result of a decided or stopped console action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    Result {
        ask_id: String,
        outcome: RunOutcome,
        detail: String,
    },
    Denied {
        ask_id: String,
        summary: String,
    },
    Stopped {
        receipt: StoppedReceipt,
        summary: String,
    },
}

/// Explicit invitation to leave the console and enter a collaborator's
/// ordinary context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffInvite {
    pub context_id: ContextId,
    pub context_label: String,
    pub character_name: String,
    pub summary: String,
}

/// Authenticated kernel snapshot of the connected console (`consoleAssistStatus`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedConsoleState {
    pub console_label: String,
    pub person_name: String,
    pub kernel_pin: KernelPinStatus,
    pub capability: AssistCapability,
    pub phase: ConsolePhase,
    pub epoch: u64,
    pub pending_proposal: Option<OneShotProposal>,
    pub last_outcome: Option<ActionOutcome>,
    pub handoff: Option<HandoffInvite>,
    pub greeting: Option<String>,
}

/// Outcome of submitting a choice from the local welcome surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WelcomeResult {
    Connected(AuthenticatedConsoleState),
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
    KernelState(AuthenticatedConsoleState),
    AssistantText(String),
    ProposalRaised(OneShotProposal),
    ActionSettled(ActionOutcome),
    TurnCompleted,
    TurnStopped(ActionOutcome),
    HandoffOffered(HandoffInvite),
    /// A submit the session sent did not run, or may not have. Carries the
    /// session's own sequence number for that submit so a delayed answer for an
    /// older submit can be told from the current one.
    SubmitRefused(SubmitFailure),
}

/// Whether the kernel is known not to have run a submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryKind {
    /// The kernel answered with a refusal: the text did not run.
    Refused,
    /// The call failed in transport. The kernel may or may not have received
    /// the text, so it must never be treated as unsent.
    Unknown,
}

/// Why a submit did not complete, for [`ConsoleEvent::SubmitRefused`].
///
/// `seq` is the 1-based count of submits the session has sent through
/// [`ConsoleAdapter::submit_assisted`] and the adapter accepted. The adapter
/// counts the same calls and echoes the number back; the session ignores an
/// answer whose number is not its one pending submit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitFailure {
    pub seq: u64,
    pub kind: DeliveryKind,
    pub reason: String,
}

/// Seam implemented by offline fixtures today and by live adapters once agreed.
pub trait ConsoleAdapter {
    fn welcome_snapshot(&self) -> WelcomeSnapshot;

    fn apply_welcome(&mut self, request: WelcomeRequest) -> WelcomeResult;

    /// Plan per-step offline C2 local setup actions without applying anything.
    fn plan_local_setup(&mut self, _request: &WelcomeRequest) -> Result<LocalSetupPlan, SetupStepError> {
        Err(SetupStepError::Other(
            "local setup step planning is not configured on this adapter".to_string(),
        ))
    }

    /// Affirmatively apply one reviewed C2 local setup step against `plan_revision`.
    /// Must fail with [`SetupStepError::Stale`] if local state changed underneath.
    fn apply_local_setup_step(
        &mut self,
        _plan_revision: u64,
        _action: BootstrapAction,
    ) -> Result<SetupStepApplied, SetupStepError> {
        Err(SetupStepError::Other(
            "local setup step apply is not configured on this adapter".to_string(),
        ))
    }

    fn submit_assisted(&mut self, text: &str) -> Result<Vec<ConsoleEvent>, GuidanceReason>;

    fn decide_one_shot(
        &mut self,
        ask_id: &str,
        epoch: u64,
        verdict: OneShotVerdict,
    ) -> Result<Vec<ConsoleEvent>, DecideError>;

    fn stop_assisted(&mut self) -> Result<Vec<ConsoleEvent>, String>;

    fn open_human_shell(&mut self) -> Result<ShellSessionState, String>;

    fn run_human_shell(&mut self, command: &str) -> Result<ShellSessionState, String>;

    fn close_human_shell(&mut self);

    fn enter_regular_context(&mut self, context_id: ContextId) -> Result<RegularContextView, String>;
}
