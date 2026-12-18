//! Deterministic offline fixtures implementing [`ConsoleAdapter`].
//!
//! No network, no real SSH keys, no credentials, no provider calls, and no
//! modifications to any live service or shared checkout.

use kaijutsu_types::ContextId;

use super::contract::{
    ActionOutcome, AssistCapability, AuthenticatedConsoleState, ConsoleAdapter, ConsoleEvent,
    ConsolePhase, GuidanceReason, HandoffInvite, HomeBootstrapState, IdentityOption,
    KernelPinStatus, KeyGuidance, ModelOption, OneShotProposal, OneShotVerdict,
    RegularContextView, ShellSessionState, WelcomeAction, WelcomeRequest, WelcomeResult,
    WelcomeSnapshot,
};

/// Scenario presets for offline rehearsal and negative testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureScenario {
    /// Empty temporary home, no existing SSH identity, scripted test model.
    FirstRehearsal,
    /// Saved local state ready to resume on restart.
    ResumableRestart,
    /// Connected kernel is too old to enforce console assistance (fail closed).
    OldKernel,
    /// Selected backend is unsupported for console assistance.
    UnsupportedBackend,
    /// Person selects no model; keep local setup and explicit `Ctrl+Z` shell.
    NoModel,
    /// Multiple ambiguous identities prevent automatic connection.
    AmbiguousIdentity,
}

/// Deterministic offline fixture recording every explicit call made by the TUI.
///
/// Tests inspect `calls` to prove that unassisted compose never executes shell,
/// that `A`/`c`/`C` never invoke decisions, and that model text never triggers
/// adapter calls.
#[derive(Debug, Clone)]
pub struct ScriptedConsoleFixture {
    pub scenario: FixtureScenario,
    pub calls: Vec<String>,
    pub shell_commands: Vec<String>,
    pub assisted_submits: Vec<String>,
    pub decisions: Vec<(String, OneShotVerdict)>,
    pub stop_count: usize,
    pub collaborator_created: bool,
    pub collaborator_id: ContextId,
    proposal_seq: u32,
    pending: Option<OneShotProposal>,
    connected_state: Option<AuthenticatedConsoleState>,
    shell_state: ShellSessionState,
}

impl ScriptedConsoleFixture {
    pub fn new(scenario: FixtureScenario) -> Self {
        Self {
            scenario,
            calls: Vec::new(),
            shell_commands: Vec::new(),
            assisted_submits: Vec::new(),
            decisions: Vec::new(),
            stop_count: 0,
            collaborator_created: false,
            collaborator_id: ContextId::new(),
            proposal_seq: 0,
            pending: None,
            connected_state: None,
            shell_state: ShellSessionState {
                cwd: "/work/project".to_string(),
                last_exit_code: 0,
                lines: vec!["kaish human shell ready (Ctrl-D or fg to return)".to_string()],
            },
        }
    }

    /// Snapshot an already-connected fixture state for tests that start past
    /// the local welcome screen.
    pub fn connected(scenario: FixtureScenario) -> Self {
        let mut fixture = Self::new(scenario);
        let snap = fixture.welcome_snapshot();
        let identity = snap.identities[0].clone();
        let model = match scenario {
            FixtureScenario::NoModel => ModelOption::NoModel,
            FixtureScenario::UnsupportedBackend => ModelOption::LocalEndpoint {
                label: "legacy-backend".to_string(),
                endpoint: "http://127.0.0.1:11434".to_string(),
            },
            _ => snap.models[0].clone(),
        };
        let req = WelcomeRequest {
            action: snap.default_action,
            identity,
            model,
            host: snap.connect_host.clone(),
            port: snap.connect_port,
        };
        let _ = fixture.apply_welcome(req);
        fixture
    }

    fn next_proposal(&mut self, prompt: &str) -> OneShotProposal {
        self.proposal_seq += 1;
        let n = self.proposal_seq;
        OneShotProposal {
            request_id: format!("req-console-{n:03}"),
            action_kind: "create_collaborator".to_string(),
            target: "rust-collab".to_string(),
            summary: format!("Create read-only Rust collaborator context (proposal #{n})"),
            exact_action: format!(
                "kj context create 'rust-collab' --character 'coder' --mount '/work/project:ro' # requested: {}",
                prompt.trim()
            ),
        }
    }
}

impl ConsoleAdapter for ScriptedConsoleFixture {
    fn welcome_snapshot(&self) -> WelcomeSnapshot {
        let default_identities = vec![
            IdentityOption::DedicatedLocal {
                key_path_hint: "~/.local/share/kaijutsu/id_ed25519".to_string(),
                recommended: true,
            },
            IdentityOption::ExistingPublic {
                label: "~/.ssh/id_ed25519.pub".to_string(),
                fingerprint_short: "SHA256:existing01".to_string(),
            },
        ];

        let default_models = vec![
            ModelOption::DetectedProviderRef {
                id: "scripted-test".to_string(),
                label: "Scripted test model".to_string(),
                reference: "fixture:scripted/annai-test".to_string(),
            },
            ModelOption::DetectedProviderRef {
                id: "anthropic-ref".to_string(),
                label: "Anthropic".to_string(),
                reference: "env:ANTHROPIC_API_KEY".to_string(),
            },
            ModelOption::SignIn {
                provider: "openai".to_string(),
                label: "OpenAI sign-in (outside chat)".to_string(),
            },
            ModelOption::LocalEndpoint {
                label: "Ollama local".to_string(),
                endpoint: "http://127.0.0.1:11434".to_string(),
            },
            ModelOption::NoModel,
        ];

        match self.scenario {
            FixtureScenario::FirstRehearsal => WelcomeSnapshot {
                home_state: HomeBootstrapState::Empty,
                default_action: WelcomeAction::StartHere,
                can_resume: false,
                connect_host: "127.0.0.1".to_string(),
                connect_port: 2222,
                identities: default_identities,
                key_guidance: KeyGuidance::default(),
                kernel_pin: KernelPinStatus::UnpinnedLocal,
                models: default_models,
                warnings: Vec::new(),
            },
            FixtureScenario::ResumableRestart => WelcomeSnapshot {
                home_state: HomeBootstrapState::Resumable {
                    saved_label: "local-console".to_string(),
                    last_context_label: "console".to_string(),
                },
                default_action: WelcomeAction::Resume,
                can_resume: true,
                connect_host: "127.0.0.1".to_string(),
                connect_port: 2222,
                identities: default_identities,
                key_guidance: KeyGuidance::default(),
                kernel_pin: KernelPinStatus::Pinned {
                    host: "127.0.0.1:2222".to_string(),
                    fingerprint_short: "SHA256:localpin01".to_string(),
                },
                models: default_models,
                warnings: Vec::new(),
            },
            FixtureScenario::OldKernel => WelcomeSnapshot {
                home_state: HomeBootstrapState::Resumable {
                    saved_label: "legacy-kernel".to_string(),
                    last_context_label: "console".to_string(),
                },
                default_action: WelcomeAction::Connect,
                can_resume: true,
                connect_host: "legacy.example".to_string(),
                connect_port: 2222,
                identities: default_identities,
                key_guidance: KeyGuidance::default(),
                kernel_pin: KernelPinStatus::Pinned {
                    host: "legacy.example:2222".to_string(),
                    fingerprint_short: "SHA256:oldkern001".to_string(),
                },
                models: default_models,
                warnings: vec![
                    "Target kernel may not advertise console-assist enforcement; assisted mode will stay disabled.".to_string(),
                ],
            },
            FixtureScenario::UnsupportedBackend => WelcomeSnapshot {
                home_state: HomeBootstrapState::Empty,
                default_action: WelcomeAction::StartHere,
                can_resume: false,
                connect_host: "127.0.0.1".to_string(),
                connect_port: 2222,
                identities: default_identities,
                key_guidance: KeyGuidance::default(),
                kernel_pin: KernelPinStatus::UnpinnedLocal,
                models: vec![
                    ModelOption::LocalEndpoint {
                        label: "legacy-backend".to_string(),
                        endpoint: "http://127.0.0.1:11434".to_string(),
                    },
                    ModelOption::NoModel,
                ],
                warnings: Vec::new(),
            },
            FixtureScenario::NoModel => WelcomeSnapshot {
                home_state: HomeBootstrapState::Empty,
                default_action: WelcomeAction::StartHere,
                can_resume: false,
                connect_host: "127.0.0.1".to_string(),
                connect_port: 2222,
                identities: default_identities,
                key_guidance: KeyGuidance::default(),
                kernel_pin: KernelPinStatus::UnpinnedLocal,
                models: vec![ModelOption::NoModel],
                warnings: Vec::new(),
            },
            FixtureScenario::AmbiguousIdentity => WelcomeSnapshot {
                home_state: HomeBootstrapState::AmbiguousIdentity {
                    candidates: vec![
                        "~/.ssh/id_ed25519".to_string(),
                        "~/.ssh/work_ed25519".to_string(),
                    ],
                },
                default_action: WelcomeAction::Connect,
                can_resume: false,
                connect_host: "host.example".to_string(),
                connect_port: 2222,
                identities: default_identities,
                key_guidance: KeyGuidance::default(),
                kernel_pin: KernelPinStatus::UnpinnedLocal,
                models: default_models,
                warnings: vec![
                    "Multiple SSH identities detected; select a dedicated local key or explicit public identity.".to_string(),
                ],
            },
        }
    }

    fn apply_welcome(&mut self, request: WelcomeRequest) -> WelcomeResult {
        self.calls.push(format!("welcome:{:?}", request.action));

        if self.scenario == FixtureScenario::AmbiguousIdentity
            && matches!(request.identity, IdentityOption::ExistingPublic { .. })
        {
            return WelcomeResult::StayLocal {
                reason: GuidanceReason::AmbiguousIdentity {
                    detail: "two SSH keys match this host; pick the dedicated local key".to_string(),
                },
                updated: self.welcome_snapshot(),
            };
        }

        let pin = KernelPinStatus::Pinned {
            host: format!("{}:{}", request.host, request.port),
            fingerprint_short: match self.scenario {
                FixtureScenario::OldKernel => "SHA256:oldkern001".to_string(),
                _ => "SHA256:localpin01".to_string(),
            },
        };

        let (capability, phase, greeting) = match self.scenario {
            FixtureScenario::OldKernel => (
                AssistCapability::Unavailable(GuidanceReason::OldKernel {
                    detected: Some("wire-4 / pre-console-assist".to_string()),
                }),
                ConsolePhase::ConnectedUnassisted,
                Some("Connected to console (unassisted: older kernel). Press Ctrl-Z for human shell.".to_string()),
            ),
            FixtureScenario::UnsupportedBackend => (
                AssistCapability::Unavailable(GuidanceReason::UnsupportedBackend {
                    backend: "legacy-backend".to_string(),
                }),
                ConsolePhase::ConnectedUnassisted,
                Some("Connected to console (unassisted: unsupported backend). Press Ctrl-Z for human shell.".to_string()),
            ),
            _ if matches!(request.model, ModelOption::NoModel) => (
                AssistCapability::Unavailable(GuidanceReason::MissingModel),
                ConsolePhase::ConnectedUnassisted,
                Some("Connected to console without a model. Press Ctrl-Z for the explicit human shell.".to_string()),
            ),
            _ => {
                let (provider, model) = match &request.model {
                    ModelOption::DetectedProviderRef { id, .. } => ("scripted".to_string(), id.clone()),
                    ModelOption::SignIn { provider, .. } => (provider.clone(), "default".to_string()),
                    ModelOption::LocalEndpoint { label, .. } => ("local".to_string(), label.clone()),
                    ModelOption::NoModel => unreachable!(),
                };
                (
                    AssistCapability::Ready {
                        stance_label: "Annai (console stance)".to_string(),
                        provider,
                        model,
                        effort: Some("medium".to_string()),
                    },
                    ConsolePhase::AssistedIdle,
                    Some(
                        "Welcome to your console. I can help you set up Kaijutsu or make a collaborator context, then invite you to switch there. Press Ctrl-Z anytime for the human shell."
                            .to_string(),
                    ),
                )
            }
        };

        let state = AuthenticatedConsoleState {
            console_label: "console".to_string(),
            person_name: "person".to_string(),
            kernel_pin: pin,
            capability,
            phase,
            pending_proposal: None,
            last_outcome: None,
            handoff: None,
            greeting,
        };
        self.connected_state = Some(state.clone());
        WelcomeResult::Connected(state)
    }

    fn submit_assisted(&mut self, text: &str) -> Result<Vec<ConsoleEvent>, GuidanceReason> {
        self.calls.push(format!("submit_assisted:{text}"));
        self.assisted_submits.push(text.to_string());

        let Some(state) = self.connected_state.as_ref() else {
            return Err(GuidanceReason::NotConnected);
        };
        if let AssistCapability::Unavailable(reason) = &state.capability {
            return Err(reason.clone());
        }

        let lower = text.to_ascii_lowercase();
        if lower.contains("stream-only") {
            // Leave the fixture in Responding so tests can exercise Stop mid-turn.
            return Ok(vec![ConsoleEvent::AssistantText(
                "Preparing a read-only collaborator outline…".to_string(),
            )]);
        }

        if lower.contains("yes") && !lower.contains("collaborator") {
            // Saying "yes" in chat implies no command and opens no proposal by itself.
            return Ok(vec![
                ConsoleEvent::AssistantText(
                    "Understood — no command was run. Tell me what collaborator or setup action you want proposed."
                        .to_string(),
                ),
                ConsoleEvent::TurnCompleted,
            ]);
        }

        let proposal = self.next_proposal(text);
        self.pending = Some(proposal.clone());
        Ok(vec![
            ConsoleEvent::AssistantText(
                "I can help you make a Rust collaborator and choose what it can see. Review this one-shot setup proposal:"
                    .to_string(),
            ),
            ConsoleEvent::ProposalRaised(proposal),
        ])
    }

    fn decide_one_shot(
        &mut self,
        request_id: &str,
        verdict: OneShotVerdict,
    ) -> Result<Vec<ConsoleEvent>, String> {
        self.calls.push(format!("decide:{request_id}:{verdict:?}"));
        self.decisions.push((request_id.to_string(), verdict));

        let Some(pending) = self.pending.take() else {
            return Err(format!("no pending proposal for {request_id}"));
        };
        if pending.request_id != request_id {
            self.pending = Some(pending);
            return Err(format!("proposal mismatch for {request_id}"));
        }

        match verdict {
            OneShotVerdict::Deny => Ok(vec![ConsoleEvent::ActionSettled(ActionOutcome::Denied {
                request_id: pending.request_id,
                summary: format!("Denied: {} (no change applied)", pending.summary),
            })]),
            OneShotVerdict::AllowOnce => {
                self.collaborator_created = true;
                let invite = HandoffInvite {
                    context_id: self.collaborator_id,
                    context_label: "rust-collab".to_string(),
                    character_name: "coder".to_string(),
                    summary: "Ordinary collaborator context ready (read-only /work/project)."
                        .to_string(),
                };
                Ok(vec![
                    ConsoleEvent::ActionSettled(ActionOutcome::AllowedOnce {
                        request_id: pending.request_id,
                        summary: format!("Allowed once: {}", pending.summary),
                        detail: "Created context 'rust-collab' (performer: coder).".to_string(),
                    }),
                    ConsoleEvent::HandoffOffered(invite),
                ])
            }
        }
    }

    fn stop_assisted(&mut self) -> Result<Vec<ConsoleEvent>, String> {
        self.calls.push("stop_assisted".to_string());
        self.stop_count += 1;
        let invalidated_pending = self.pending.take().is_some();
        Ok(vec![ConsoleEvent::TurnStopped(ActionOutcome::Stopped {
            summary: if invalidated_pending {
                "Stopped assistant turn and cleared the pending proposal.".to_string()
            } else {
                "Stopped assistant turn.".to_string()
            },
            invalidated_pending,
        })])
    }

    fn open_human_shell(&mut self) -> Result<ShellSessionState, String> {
        self.calls.push("open_human_shell".to_string());
        Ok(self.shell_state.clone())
    }

    fn run_human_shell(&mut self, command: &str) -> Result<ShellSessionState, String> {
        self.calls.push(format!("run_human_shell:{command}"));
        self.shell_commands.push(command.to_string());
        self.shell_state.lines.push(format!("$ {command}"));
        self.shell_state
            .lines
            .push(format!("(fixture shell ran: {command})"));
        Ok(self.shell_state.clone())
    }

    fn close_human_shell(&mut self) {
        self.calls.push("close_human_shell".to_string());
    }

    fn enter_regular_context(
        &mut self,
        context_id: ContextId,
    ) -> Result<RegularContextView, String> {
        self.calls
            .push(format!("enter_regular_context:{}", context_id.short()));
        if !self.collaborator_created || context_id != self.collaborator_id {
            return Err("collaborator context does not exist yet".to_string());
        }
        Ok(RegularContextView {
            context_id,
            label: "rust-collab".to_string(),
            performer: "coder".to_string(),
            is_console: false,
            lines: vec![
                "Context 'rust-collab' (performer: coder) — ordinary context.".to_string(),
            ],
        })
    }
}
