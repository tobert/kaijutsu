//! Deterministic offline fixtures implementing [`ConsoleAdapter`].
//!
//! No network, no real SSH keys, no credentials, no provider calls, and no
//! modifications to any live service or shared checkout.

use std::collections::HashSet;

use kaijutsu_types::ContextId;

use super::contract::{
    ActionOutcome, AssistCapability, AuthenticatedConsoleState, BootstrapAction,
    BootstrapReadiness, BootstrapStatus, BootstrapStep, BootstrapStepState, ConsoleAdapter,
    ConsoleEvent, ConsolePhase, DecideError, GuidanceReason, HandoffInvite, HomeBootstrapState,
    IdentityOption, KernelPinStatus, KeyGuidance, KeyRole, LocalSetupPlan, LocalSetupStepProposal,
    ModelOption, OneShotProposal, OneShotVerdict, ProposalOp, RegularContextView, RunOutcome,
    SetupStepApplied, SetupStepError, ShellSessionState, StoppedReceipt, WelcomeAction,
    WelcomeRequest, WelcomeResult, WelcomeSnapshot,
};

/// Scenario presets for offline rehearsal and negative testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureScenario {
    /// Empty temporary home, no existing SSH identity, scripted test model.
    FirstRehearsal,
    /// Offline C2 per-step local setup rehearsal through resumable `ReadyNoModel`
    /// state without inventing kernel trust.
    LocalStepRehearsal,
    /// Saved local state ready to resume on restart.
    ResumableRestart,
    /// Connected kernel lacks `consoleAssistStatus` (wire-5 unimplemented -> fail closed).
    OldKernel,
    /// Connection uses a `SpecializedMcp` key rather than a `User`-role key (`not_user_key`).
    NotUserKey,
    /// Kernel console assistance is not configured (`not_configured`).
    NotConfigured,
    /// Selected backend is unsupported for console assistance.
    UnsupportedBackend,
    /// Person selects no model; keep local setup and explicit `Ctrl+Z` shell.
    NoModel,
    /// Multiple ambiguous identities prevent automatic connection.
    AmbiguousIdentity,
    /// Proposal carries a very long kernel-built effect string for tiny-terminal truncation tests.
    LongEffectProposal,
}

/// Deterministic offline fixture recording every explicit call made by the TUI.
#[derive(Debug, Clone)]
pub struct ScriptedConsoleFixture {
    pub scenario: FixtureScenario,
    pub calls: Vec<String>,
    pub shell_commands: Vec<String>,
    pub assisted_submits: Vec<String>,
    /// Submits this fixture accepted (returned `Ok` for). The session numbers
    /// its submits the same way, so a test builds a
    /// [`ConsoleEvent::SubmitRefused`] for the latest one with this count.
    pub accepted_submits: u64,
    pub decisions: Vec<(String, u64, OneShotVerdict)>,
    pub refused_stale_decisions: Vec<String>,
    pub applied_setup_actions: Vec<BootstrapAction>,
    pub refused_stale_setup_revisions: Vec<u64>,
    pub stop_count: usize,
    pub collaborator_created: bool,
    pub collaborator_id: ContextId,
    pub epoch: u64,
    proposal_seq: u32,
    pending: Option<OneShotProposal>,
    abandoned_asks: HashSet<String>,
    decided_asks: HashSet<String>,
    connected_state: Option<AuthenticatedConsoleState>,
    shell_state: ShellSessionState,
    /// Synthetic C2 local bootstrap state used by [`FixtureScenario::LocalStepRehearsal`].
    bootstrap: Option<BootstrapStatus>,
    planned_model_choice: ModelOption,
}

impl ScriptedConsoleFixture {
    pub fn new(scenario: FixtureScenario) -> Self {
        let bootstrap = (scenario == FixtureScenario::LocalStepRehearsal).then(|| BootstrapStatus {
            plan_revision: 1,
            host_pin: None,
            identity_fingerprint: None,
            identity_principal: None,
            identity_role: KeyRole::Unknown,
            root: None,
            roster: None,
            model: None,
            steps: vec![
                (BootstrapStep::Pin, BootstrapStepState::Pending),
                (BootstrapStep::Identity, BootstrapStepState::Pending),
                (BootstrapStep::Root, BootstrapStepState::Pending),
                (BootstrapStep::Model, BootstrapStepState::Pending),
                (BootstrapStep::Roster, BootstrapStepState::Pending),
            ],
            blockers: Vec::new(),
            readiness: BootstrapReadiness::NeedsSetup,
        });
        Self {
            scenario,
            calls: Vec::new(),
            shell_commands: Vec::new(),
            assisted_submits: Vec::new(),
            accepted_submits: 0,
            decisions: Vec::new(),
            refused_stale_decisions: Vec::new(),
            applied_setup_actions: Vec::new(),
            refused_stale_setup_revisions: Vec::new(),
            stop_count: 0,
            collaborator_created: false,
            collaborator_id: ContextId::new(),
            epoch: 1,
            proposal_seq: 0,
            pending: None,
            abandoned_asks: HashSet::new(),
            decided_asks: HashSet::new(),
            connected_state: None,
            shell_state: ShellSessionState {
                cwd: "/work/project".to_string(),
                last_exit_code: 0,
                lines: vec!["kaish human shell ready (Ctrl-D or fg to return)".to_string()],
            },
            bootstrap,
            planned_model_choice: ModelOption::NoModel,
        }
    }

    /// Simulate an external local-state mutation (e.g. another process edited
    /// local bootstrap files) to test stale-plan rejection in step review.
    pub fn bump_local_bootstrap_revision(&mut self, note: &str) {
        if let Some(bs) = self.bootstrap.as_mut() {
            bs.plan_revision += 1;
            self.calls.push(format!("external_bootstrap_change:r{}:{note}", bs.plan_revision));
        }
    }

    pub fn bootstrap_status(&self) -> Option<&BootstrapStatus> {
        self.bootstrap.as_ref()
    }

    fn pending_setup_steps(&self, bs: &BootstrapStatus) -> Vec<LocalSetupStepProposal> {
        let mut raw: Vec<(BootstrapStep, BootstrapAction, String, String)> = Vec::new();
        for (step, state) in &bs.steps {
            if !matches!(state, BootstrapStepState::Pending) {
                continue;
            }
            let entry = match step {
                BootstrapStep::Pin => (
                    *step,
                    BootstrapAction::PinHost,
                    "127.0.0.1:2222 (known_hosts)".to_string(),
                    "Pin local kernel host fingerprint SHA256:localpin01 in isolated local home (loopback only).".to_string(),
                ),
                BootstrapStep::Identity => (
                    *step,
                    BootstrapAction::RecordIdentity,
                    "~/.local/share/kaijutsu/id_ed25519 (role: User)".to_string(),
                    "Create dedicated local User-role SSH key SHA256:userkey001 (separate from MCP keys; no private material shown).".to_string(),
                ),
                BootstrapStep::Root => (
                    *step,
                    BootstrapAction::EnsureRoot,
                    "root console (owner: person)".to_string(),
                    "Ensure local root console metadata for owner 'person' with no model assigned to root.".to_string(),
                ),
                BootstrapStep::Model => match &self.planned_model_choice {
                    ModelOption::NoModel => (
                        *step,
                        BootstrapAction::ConfigureBackend,
                        "backend: none (NoModel)".to_string(),
                        "Record explicit no-model local preference (keep setup view and Ctrl-Z shell usable; no provider calls).".to_string(),
                    ),
                    other => (
                        *step,
                        BootstrapAction::ConfigureBackend,
                        format!("backend ref: {}", other.display_label()),
                        format!("Record selected non-secret model reference '{}' (credentials stay out of chat).", other.display_label()),
                    ),
                },
                BootstrapStep::Roster => (
                    *step,
                    BootstrapAction::EnsureMinimumRoster,
                    "minimum local roster (console only)".to_string(),
                    "Verify minimum local roster entry (root console only; no extra background actors).".to_string(),
                ),
            };
            raw.push(entry);
        }
        let total = raw.len();
        raw.into_iter()
            .enumerate()
            .map(|(idx, (step, action, target, proposed_effect))| LocalSetupStepProposal {
                plan_revision: bs.plan_revision,
                step,
                action,
                target,
                proposed_effect,
                step_index: idx + 1,
                total_steps: total,
            })
            .collect()
    }

    fn next_proposal(&mut self) -> OneShotProposal {
        self.proposal_seq += 1;
        let n = self.proposal_seq;
        let label = "rust-collab".to_string();
        let template = "coder".to_string();
        let effect = if self.scenario == FixtureScenario::LongEffectProposal {
            format!(
                "creates context '{label}' performed by '{template}', supervisor: your console, no turn; \
                 read-only workspace view '/work/project', no host shell exec, no VFS write grants, \
                 no standing approval rules, no guardian bypass, no autonomous wake, \
                 no background ticks, and FINAL-TAIL-MARKER-VERIFIED at end of kernel summary"
            )
        } else {
            format!(
                "creates context '{label}' performed by '{template}', supervisor: your console, no turn"
            )
        };
        OneShotProposal {
            ask_id: format!("ask-console-{n:03}"),
            epoch: self.epoch,
            op: ProposalOp::CreateCollaborator { label, template },
            effect,
            undo_hint: "kj context archive 'rust-collab' --confirm".to_string(),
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
            FixtureScenario::LocalStepRehearsal => {
                let bs = self.bootstrap.clone().expect("local step rehearsal bootstrap");
                let ready = bs.readiness != BootstrapReadiness::NeedsSetup;
                let home_state = if ready {
                    HomeBootstrapState::Resumable {
                        saved_label: "local-console".to_string(),
                        last_context_label: "console".to_string(),
                    }
                } else {
                    HomeBootstrapState::Empty
                };
                let kernel_pin = match &bs.host_pin {
                    Some(fp) => KernelPinStatus::Pinned {
                        host: "127.0.0.1:2222".to_string(),
                        fingerprint_short: fp.clone(),
                    },
                    None => KernelPinStatus::UnpinnedLocal,
                };
                WelcomeSnapshot {
                    home_state,
                    default_action: if ready {
                        WelcomeAction::Resume
                    } else {
                        WelcomeAction::StartHere
                    },
                    can_resume: ready,
                    connect_host: "127.0.0.1".to_string(),
                    connect_port: 2222,
                    identities: default_identities,
                    key_guidance: KeyGuidance::default(),
                    kernel_pin,
                    models: vec![
                        ModelOption::NoModel,
                        ModelOption::DetectedProviderRef {
                            id: "scripted-test".to_string(),
                            label: "Scripted test model".to_string(),
                            reference: "fixture:scripted/annai-test".to_string(),
                        },
                    ],
                    warnings: bs.blockers.clone(),
                    bootstrap: Some(bs),
                }
            }
            FixtureScenario::FirstRehearsal | FixtureScenario::LongEffectProposal => WelcomeSnapshot {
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
                bootstrap: None,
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
                bootstrap: None,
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
                    "Target kernel may not implement consoleAssistStatus; assisted mode will stay off.".to_string(),
                ],
                bootstrap: None,
            },
            FixtureScenario::NotUserKey => WelcomeSnapshot {
                home_state: HomeBootstrapState::Resumable {
                    saved_label: "mcp-key-session".to_string(),
                    last_context_label: "console".to_string(),
                },
                default_action: WelcomeAction::Connect,
                can_resume: true,
                connect_host: "host.example".to_string(),
                connect_port: 2222,
                identities: default_identities,
                key_guidance: KeyGuidance::default(),
                kernel_pin: KernelPinStatus::Pinned {
                    host: "host.example:2222".to_string(),
                    fingerprint_short: "SHA256:hostpin001".to_string(),
                },
                models: default_models,
                warnings: Vec::new(),
                bootstrap: None,
            },
            FixtureScenario::NotConfigured => WelcomeSnapshot {
                home_state: HomeBootstrapState::Resumable {
                    saved_label: "unconfigured-assist".to_string(),
                    last_context_label: "console".to_string(),
                },
                default_action: WelcomeAction::Connect,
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
                bootstrap: None,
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
                bootstrap: None,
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
                bootstrap: None,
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
                bootstrap: None,
            },
        }
    }

    fn plan_local_setup(&mut self, request: &WelcomeRequest) -> Result<LocalSetupPlan, SetupStepError> {
        self.calls.push(format!("plan_local_setup:{:?}", request.action));
        self.planned_model_choice = request.model.clone();
        let Some(bs) = self.bootstrap.clone() else {
            return Err(SetupStepError::Other(
                "no local C2 bootstrap status on this fixture".to_string(),
            ));
        };
        let steps = self.pending_setup_steps(&bs);
        Ok(LocalSetupPlan {
            plan_revision: bs.plan_revision,
            status: bs,
            steps,
        })
    }

    fn apply_local_setup_step(
        &mut self,
        plan_revision: u64,
        action: BootstrapAction,
    ) -> Result<SetupStepApplied, SetupStepError> {
        self.calls.push(format!("apply_setup_step:r{plan_revision}:{action:?}"));
        let Some(bs) = self.bootstrap.as_mut() else {
            return Err(SetupStepError::Other(
                "no local C2 bootstrap status on this fixture".to_string(),
            ));
        };
        if bs.plan_revision != plan_revision {
            let actual = bs.plan_revision;
            self.refused_stale_setup_revisions.push(plan_revision);
            return Err(SetupStepError::Stale {
                expected_revision: plan_revision,
                actual_revision: actual,
                reason: "local bootstrap state changed since plan was reviewed".to_string(),
            });
        }

        let summary = match action {
            BootstrapAction::PinHost => {
                bs.host_pin = Some("SHA256:localpin01".to_string());
                set_step_state(&mut bs.steps, BootstrapStep::Pin, BootstrapStepState::Complete);
                "Pinned loopback kernel host fingerprint SHA256:localpin01.".to_string()
            }
            BootstrapAction::RecordIdentity => {
                bs.identity_fingerprint = Some("SHA256:userkey001".to_string());
                bs.identity_principal = Some("person".to_string());
                bs.identity_role = KeyRole::User;
                set_step_state(&mut bs.steps, BootstrapStep::Identity, BootstrapStepState::Complete);
                "Recorded dedicated local User-role identity SHA256:userkey001.".to_string()
            }
            BootstrapAction::EnsureRoot => {
                bs.root = Some("console".to_string());
                set_step_state(&mut bs.steps, BootstrapStep::Root, BootstrapStepState::Complete);
                "Ensured root console record for owner 'person' (no model on root).".to_string()
            }
            BootstrapAction::ConfigureBackend => match &self.planned_model_choice {
                ModelOption::NoModel => {
                    bs.model = None;
                    set_step_state(&mut bs.steps, BootstrapStep::Model, BootstrapStepState::NoModel);
                    "Recorded explicit no-model configuration.".to_string()
                }
                other => {
                    bs.model = Some(other.display_label());
                    set_step_state(&mut bs.steps, BootstrapStep::Model, BootstrapStepState::Complete);
                    format!("Recorded model reference '{}'.", other.display_label())
                }
            },
            BootstrapAction::EnsureMinimumRoster => {
                bs.roster = Some("console".to_string());
                set_step_state(&mut bs.steps, BootstrapStep::Roster, BootstrapStepState::Complete);
                "Verified minimum local roster (root console only).".to_string()
            }
        };

        self.applied_setup_actions.push(action);
        bs.plan_revision += 1;

        let all_done = bs
            .steps
            .iter()
            .all(|(_, st)| matches!(st, BootstrapStepState::Complete | BootstrapStepState::NoModel));
        if all_done {
            bs.readiness = if bs.model.is_none() {
                BootstrapReadiness::ReadyNoModel
            } else {
                BootstrapReadiness::Ready
            };
        }

        let updated_status = bs.clone();
        let next_step = self.pending_setup_steps(&updated_status).into_iter().next();
        let updated_welcome = self.welcome_snapshot();
        Ok(SetupStepApplied {
            applied_action: action,
            summary,
            updated_status,
            updated_welcome,
            next_step,
        })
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

        if self.scenario == FixtureScenario::LocalStepRehearsal {
            let bs = self.bootstrap.as_ref().expect("bootstrap");
            if bs.readiness == BootstrapReadiness::NeedsSetup {
                return WelcomeResult::StayLocal {
                    reason: GuidanceReason::NotConnected,
                    updated: self.welcome_snapshot(),
                };
            }
            // Resuming a local no-model home connects unassisted — NEVER invents
            // authenticated model assistance!
            let state = AuthenticatedConsoleState {
                console_label: "console".to_string(),
                person_name: "person".to_string(),
                kernel_pin: KernelPinStatus::Pinned {
                    host: format!("{}:{}", request.host, request.port),
                    fingerprint_short: bs
                        .host_pin
                        .clone()
                        .unwrap_or_else(|| "SHA256:localpin01".to_string()),
                },
                capability: AssistCapability::Unavailable(GuidanceReason::MissingModel),
                phase: ConsolePhase::ConnectedUnassisted,
                epoch: self.epoch,
                pending_proposal: None,
                last_outcome: None,
                handoff: None,
                greeting: Some(
                    "Resumed local console (unassisted: no model configured). Press Ctrl-Z for explicit human shell."
                        .to_string(),
                ),
            };
            self.connected_state = Some(state.clone());
            return WelcomeResult::Connected(state);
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
                    detected: Some("consoleAssistStatus unimplemented".to_string()),
                }),
                ConsolePhase::ConnectedUnassisted,
                Some("Connected to console (unassisted: older kernel). Press Ctrl-Z for human shell.".to_string()),
            ),
            FixtureScenario::NotUserKey => (
                AssistCapability::Unavailable(GuidanceReason::NotUserKey {
                    key_role: "SpecializedMcp".to_string(),
                }),
                ConsolePhase::ConnectedUnassisted,
                Some("Connected to console (unassisted: non-User key). Press Ctrl-Z for human shell.".to_string()),
            ),
            FixtureScenario::NotConfigured => (
                AssistCapability::Unavailable(GuidanceReason::NotConfigured),
                ConsolePhase::ConnectedUnassisted,
                Some("Connected to console (unassisted: assistance not configured). Press Ctrl-Z for human shell.".to_string()),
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
            epoch: self.epoch,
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
            self.accepted_submits += 1;
            return Ok(vec![ConsoleEvent::AssistantText(
                "Preparing a read-only collaborator outline…".to_string(),
            )]);
        }

        if lower.contains("yes") && !lower.contains("collaborator") {
            self.accepted_submits += 1;
            return Ok(vec![
                ConsoleEvent::AssistantText(
                    "Understood — no command was run. Tell me what collaborator or setup action you want proposed."
                        .to_string(),
                ),
                ConsoleEvent::TurnCompleted,
            ]);
        }

        let proposal = self.next_proposal();
        self.pending = Some(proposal.clone());
        self.accepted_submits += 1;
        Ok(vec![
            ConsoleEvent::AssistantText(
                "I can help you make a Rust collaborator and choose what it can see. Review the kernel proposal below:"
                    .to_string(),
            ),
            ConsoleEvent::ProposalRaised(proposal),
        ])
    }

    fn decide_one_shot(
        &mut self,
        ask_id: &str,
        epoch: u64,
        verdict: OneShotVerdict,
    ) -> Result<Vec<ConsoleEvent>, DecideError> {
        self.calls.push(format!("decide:{ask_id}@e{epoch}:{verdict:?}"));

        if self.scenario == FixtureScenario::NotUserKey {
            return Err(DecideError::NotUserKey {
                key_role: "SpecializedMcp".to_string(),
            });
        }

        if self.abandoned_asks.contains(ask_id) {
            self.refused_stale_decisions.push(ask_id.to_string());
            return Err(DecideError::Stale {
                ask_id: ask_id.to_string(),
                reason: "ask was abandoned by stop".to_string(),
            });
        }
        if self.decided_asks.contains(ask_id) {
            self.refused_stale_decisions.push(ask_id.to_string());
            return Err(DecideError::Stale {
                ask_id: ask_id.to_string(),
                reason: "ask was already decided".to_string(),
            });
        }
        if epoch != self.epoch {
            self.refused_stale_decisions.push(ask_id.to_string());
            return Err(DecideError::Stale {
                ask_id: ask_id.to_string(),
                reason: format!("epoch mismatch: got {epoch}, current {}", self.epoch),
            });
        }

        let Some(pending) = self.pending.take() else {
            self.refused_stale_decisions.push(ask_id.to_string());
            return Err(DecideError::Stale {
                ask_id: ask_id.to_string(),
                reason: "no pending proposal".to_string(),
            });
        };
        if pending.ask_id != ask_id {
            self.pending = Some(pending);
            self.refused_stale_decisions.push(ask_id.to_string());
            return Err(DecideError::Stale {
                ask_id: ask_id.to_string(),
                reason: "ask id does not match active proposal".to_string(),
            });
        }

        self.decisions.push((ask_id.to_string(), epoch, verdict));
        self.decided_asks.insert(ask_id.to_string());

        match verdict {
            OneShotVerdict::Deny => Ok(vec![ConsoleEvent::ActionSettled(ActionOutcome::Denied {
                ask_id: pending.ask_id,
                summary: format!("Denied {} (no change applied)", pending.op.kind_name()),
            })]),
            OneShotVerdict::AllowOnce => {
                self.collaborator_created = true;
                let invite = HandoffInvite {
                    context_id: self.collaborator_id,
                    context_label: pending.op.target_label().to_string(),
                    character_name: pending.op.template_name().to_string(),
                    summary: "Ordinary collaborator context ready (supervisor: your console, no turn)."
                        .to_string(),
                };
                Ok(vec![
                    ConsoleEvent::ActionSettled(ActionOutcome::Result {
                        ask_id: pending.ask_id,
                        outcome: RunOutcome::Done,
                        detail: format!(
                            "Created context '{}' performed by '{}' (no turn started).",
                            pending.op.target_label(),
                            pending.op.template_name()
                        ),
                    }),
                    ConsoleEvent::HandoffOffered(invite),
                ])
            }
        }
    }

    fn stop_assisted(&mut self) -> Result<Vec<ConsoleEvent>, String> {
        self.calls.push("stop_assisted".to_string());
        self.stop_count += 1;
        let mut abandoned_ask_ids = Vec::new();
        if let Some(pending) = self.pending.take() {
            self.abandoned_asks.insert(pending.ask_id.clone());
            abandoned_ask_ids.push(pending.ask_id);
        }
        let stopped_epoch = self.epoch;
        self.epoch += 1;
        let receipt = StoppedReceipt {
            epoch: stopped_epoch,
            abandoned_ask_ids: abandoned_ask_ids.clone(),
            turn_cancelled: true,
        };
        let summary = if abandoned_ask_ids.is_empty() {
            format!("Stopped assistant turn (epoch {stopped_epoch}).")
        } else {
            format!(
                "Stopped assistant turn (epoch {stopped_epoch}); abandoned {}.",
                abandoned_ask_ids.join(", ")
            )
        };
        Ok(vec![ConsoleEvent::TurnStopped(ActionOutcome::Stopped {
            receipt,
            summary,
        })])
    }

    fn open_human_shell(&mut self) -> Result<ShellSessionState, String> {
        self.calls.push("open_human_shell".to_string());
        if self.connected_state.is_none() {
            return Err("human shell requires an active kernel connection".to_string());
        }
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

fn set_step_state(
    steps: &mut [(BootstrapStep, BootstrapStepState)],
    target: BootstrapStep,
    new_state: BootstrapStepState,
) {
    for (step, state) in steps.iter_mut() {
        if *step == target {
            *state = new_state;
            return;
        }
    }
}
