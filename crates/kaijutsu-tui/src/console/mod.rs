//! Console onboarding, local setup step review, assisted compose, one-shot
//! review, and handoff views.
//!
//! This module owns the TUI presentation and local interaction model for the
//! person-owned console across the six shared states:
//! - [`ConsolePhase::LocalWelcome`] (including offline per-step C2 local setup review)
//! - [`ConsolePhase::ConnectedUnassisted`]
//! - [`ConsolePhase::AssistedIdle`]
//! - [`ConsolePhase::Responding`]
//! - [`ConsolePhase::WaitingForOneDecision`]
//! - [`ConsolePhase::Stopped`]
//!
//! Boundary split:
//! - Enforcement of kernel turn admission, one-shot execution, and stop
//!   invalidation belongs to Lane A (`consoleAssistStatus`,
//!   `consoleAssistSubmit`, `consoleAssistDecide`, `consoleAssistStop`).
//! - Offline bootstrap inspection, planning, and step application belong to
//!   C2 (`PinHost`, `RecordIdentity`, `EnsureRoot`, `ConfigureBackend`,
//!   `EnsureMinimumRoster`).
//! - Local setup step review stays strictly offline inside
//!   [`ConsolePhase::LocalWelcome`] and is visually and structurally distinct
//!   from authenticated kernel one-shot assist proposals; completing local
//!   setup never invents kernel authentication or model assistance.

pub mod contract;
pub mod fixture;
pub mod host;
pub mod live;
pub mod render;
pub mod state;

#[cfg(test)]
mod tests;

pub use contract::{
    ActionOutcome, AssistCapability, AuthenticatedConsoleState, BootstrapAction,
    BootstrapReadiness, BootstrapStatus, BootstrapStep, BootstrapStepState, ConsoleAdapter,
    ConsoleEvent, ConsolePhase, DecideError, DeliveryKind, GuidanceReason, HandoffInvite, HomeBootstrapState,
    IdentityOption, KernelPinStatus, KeyGuidance, KeyRole, LocalSetupPlan, LocalSetupStepProposal,
    ModelOption, OneShotProposal, OneShotVerdict, ProposalOp, RegularContextView, RunOutcome,
    SetupStepApplied, SetupStepError, ShellSessionState, StoppedReceipt, SubmitFailure, WelcomeAction,
    WelcomeRequest, WelcomeResult, WelcomeSnapshot,
};
pub use fixture::{FixtureScenario, ScriptedConsoleFixture};
pub use render::{draw_session, render_console, render_session, render_welcome};
pub use state::{
    ActiveSurface, ConsoleNotice, ConsoleSession, HeldDraft, PendingSubmit, LocalSetupReviewState, PROPOSAL_ARM_HOLD_MS,
    StepReviewChoice, TranscriptEntry, WelcomeFocus,
};
