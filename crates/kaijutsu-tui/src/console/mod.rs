//! Console onboarding, assisted compose, one-shot review, and handoff views.
//!
//! This module owns the TUI presentation and local interaction model for the
//! person-owned console across the six shared states:
//! - [`ConsolePhase::LocalWelcome`]
//! - [`ConsolePhase::ConnectedUnassisted`]
//! - [`ConsolePhase::AssistedIdle`]
//! - [`ConsolePhase::Responding`]
//! - [`ConsolePhase::WaitingForOneDecision`]
//! - [`ConsolePhase::Stopped`]
//!
//! Boundary split:
//! - Enforcement of kernel turn admission, one-shot execution, and stop
//!   invalidation belongs to the kernel/RPC layer (`consoleAssistStatus`,
//!   `consoleAssistSubmit`, `consoleAssistDecide`, `consoleAssistStop`).
//! - Bootstrap inspection, key generation, and kernel pinning facts belong to
//!   the local bootstrap layer.
//! - This module renders authenticated kernel facts and routes explicit human
//!   actions through [`ConsoleAdapter`]. Model text never appears in the review
//!   pane, never authorizes execution, never changes console state, and never
//!   triggers a context switch. Ordinary compose never falls back to implicit
//!   shell execution on this path; `Ctrl+Z` opens the explicit human shell once
//!   connected (never spawning a local shell before connection) and preserves
//!   the compose draft.

pub mod contract;
pub mod fixture;
pub mod render;
pub mod state;

#[cfg(test)]
mod tests;

pub use contract::{
    ActionOutcome, AssistCapability, AuthenticatedConsoleState, ConsoleAdapter, ConsoleEvent,
    ConsolePhase, DecideError, GuidanceReason, HandoffInvite, HomeBootstrapState, IdentityOption,
    KernelPinStatus, KeyGuidance, ModelOption, OneShotProposal, OneShotVerdict, ProposalOp,
    RegularContextView, RunOutcome, ShellSessionState, StoppedReceipt, WelcomeAction,
    WelcomeRequest, WelcomeResult, WelcomeSnapshot, WelcomeStatusSummary,
};
pub use fixture::{FixtureScenario, ScriptedConsoleFixture};
pub use render::{draw_session, render_console, render_session, render_welcome};
pub use state::{
    ActiveSurface, ConsoleNotice, ConsoleSession, PROPOSAL_ARM_HOLD_MS, TranscriptEntry,
    WelcomeFocus,
};
