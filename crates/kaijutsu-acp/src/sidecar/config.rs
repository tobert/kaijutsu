//! Capability-driven mode, model, and effort negotiation for ACP sessions.

use agent_client_protocol::Agent;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigOptionValue, SessionConfigSelectOptions, SessionId, SessionModeState,
    SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use anyhow::{Context, Result};
use clap::ValueEnum;

/// Reasoning effort choices accepted by `--effort` and `kj drive --effort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EffortLevel {
    Low,
    Medium,
    High,
    Max,
}

impl EffortLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            EffortLevel::Low => "low",
            EffortLevel::Medium => "medium",
            EffortLevel::High => "high",
            EffortLevel::Max => "max",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Some(EffortLevel::Low),
            "medium" => Some(EffortLevel::Medium),
            "high" => Some(EffortLevel::High),
            "max" => Some(EffortLevel::Max),
            _ => None,
        }
    }

    /// Preferred agent option values in fallback order.
    pub const fn candidates(self) -> &'static [&'static str] {
        match self {
            EffortLevel::Low => &["low"],
            EffortLevel::Medium => &["medium"],
            EffortLevel::High => &["high"],
            EffortLevel::Max => &["xhigh", "max", "high"],
        }
    }
}

/// Session mode choices accepted by `--mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeChoice {
    Default,
    #[value(alias = "acceptEdits")]
    AcceptEdits,
    Auto,
    Plan,
    #[value(alias = "bypassPermissions")]
    BypassPermissions,
}

impl ModeChoice {
    pub const fn as_kebab(self) -> &'static str {
        match self {
            ModeChoice::Default => "default",
            ModeChoice::AcceptEdits => "accept-edits",
            ModeChoice::Auto => "auto",
            ModeChoice::Plan => "plan",
            ModeChoice::BypassPermissions => "bypass-permissions",
        }
    }
}

/// Latest advertised configuration options and legacy modes for the ACP session.
#[derive(Debug, Clone, Default)]
pub struct SessionConfigState {
    pub config_options: Vec<SessionConfigOption>,
    pub modes: Option<SessionModeState>,
}

impl SessionConfigState {
    pub fn from_new_session(
        config_options: Vec<SessionConfigOption>,
        modes: Option<SessionModeState>,
    ) -> Self {
        Self { config_options, modes }
    }

    pub fn update_options(&mut self, config_options: Vec<SessionConfigOption>) {
        self.config_options = config_options;
    }

    pub fn update_current_mode(&mut self, mode_id: agent_client_protocol::v1::schema::SessionModeId) {
        if let Some(modes) = &mut self.modes {
            modes.current_mode_id = mode_id;
        }
    }

    /// Return the current value of the effort selector (`thought_level` or `effort`), if advertised.
    pub fn current_effort(&self) -> Option<String> {
        find_effort_option(&self.config_options).and_then(|opt| match &opt.kind {
            SessionConfigKind::Select(select) => Some(select.current_value.0.to_string()),
            _ => None,
        })
    }
}

/// Request selected for applying a session mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeRequest {
    ConfigOption(SetSessionConfigOptionRequest),
    Mode(SetSessionModeRequest),
}

/// Normalize mode spelling aliases between kebab-case and camelCase.
pub fn mode_candidates(requested: &str) -> Vec<&str> {
    match requested {
        "accept-edits" | "acceptEdits" => vec!["accept-edits", "acceptEdits"],
        "bypass-permissions" | "bypassPermissions" => vec!["bypass-permissions", "bypassPermissions"],
        other => vec![other],
    }
}

fn select_value_ids(options: &SessionConfigSelectOptions) -> Vec<&str> {
    match options {
        SessionConfigSelectOptions::Ungrouped(items) => {
            items.iter().map(|item| item.value.0.as_ref()).collect()
        }
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter().map(|item| item.value.0.as_ref()))
            .collect(),
        _ => Vec::new(),
    }
}

fn find_mode_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    options.iter().find(|opt| {
        opt.id.0.as_ref() == "mode"
            || matches!(opt.category, Some(SessionConfigOptionCategory::Mode))
    })
}

fn find_model_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    options.iter().find(|opt| {
        opt.id.0.as_ref() == "model"
            || matches!(opt.category, Some(SessionConfigOptionCategory::Model))
    })
}

fn find_effort_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    options.iter().find(|opt| {
        matches!(opt.id.0.as_ref(), "thought_level" | "effort")
            || matches!(opt.category, Some(SessionConfigOptionCategory::ThoughtLevel))
    })
}

/// Plan a mode change: prefer `configOptions` over legacy `modes`.
pub fn plan_mode_request(
    session_id: &SessionId,
    requested: &str,
    state: &SessionConfigState,
) -> Option<ModeRequest> {
    let candidates = mode_candidates(requested);
    if let Some(opt) = find_mode_option(&state.config_options)
        && let SessionConfigKind::Select(select) = &opt.kind
    {
        let values = select_value_ids(&select.options);
        if let Some(matched) = candidates
            .iter()
            .find_map(|cand| values.iter().find(|v| v.eq_ignore_ascii_case(cand)))
        {
            return Some(ModeRequest::ConfigOption(SetSessionConfigOptionRequest::new(
                session_id.clone(),
                opt.id.clone(),
                SessionConfigOptionValue::value_id((*matched).to_string()),
            )));
        }
    }
    if let Some(modes) = &state.modes
        && let Some(matched) = candidates.iter().find_map(|cand| {
            modes
                .available_modes
                .iter()
                .find(|mode| mode.id.0.as_ref().eq_ignore_ascii_case(cand))
        })
    {
        return Some(ModeRequest::Mode(SetSessionModeRequest::new(
            session_id.clone(),
            matched.id.clone(),
        )));
    }
    None
}

/// Plan a model change when the agent advertises a `model` config option.
pub fn plan_model_request(
    session_id: &SessionId,
    model: &str,
    state: &SessionConfigState,
) -> Option<SetSessionConfigOptionRequest> {
    let opt = find_model_option(&state.config_options)?;
    Some(SetSessionConfigOptionRequest::new(
        session_id.clone(),
        opt.id.clone(),
        SessionConfigOptionValue::value_id(model.to_string()),
    ))
}

/// Plan an effort change against the agent's advertised `thought_level` or `effort` option.
pub fn plan_effort_request(
    level: &str,
    state: &SessionConfigState,
) -> Option<(SessionConfigId, String)> {
    let opt = find_effort_option(&state.config_options)?;
    let SessionConfigKind::Select(select) = &opt.kind else {
        return None;
    };
    let values = select_value_ids(&select.options);
    let parsed = EffortLevel::parse_str(level);
    let matched = match parsed {
        Some(effort) => effort
            .candidates()
            .iter()
            .find_map(|cand| values.iter().find(|v| v.eq_ignore_ascii_case(cand))),
        None => values.iter().find(|v| v.eq_ignore_ascii_case(level)),
    }?;
    Some((opt.id.clone(), (*matched).to_string()))
}

pub async fn apply_mode(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    requested: &str,
    state: &parking_lot::Mutex<SessionConfigState>,
) -> Result<bool> {
    let plan = {
        let guard = state.lock();
        plan_mode_request(session_id, requested, &guard)
    };
    let Some(req) = plan else {
        tracing::debug!(mode = requested, "agent does not advertise requested session mode; skipping");
        return Ok(false);
    };
    match req {
        ModeRequest::ConfigOption(req) => {
            let resp = cx
                .send_request(req)
                .block_task()
                .await
                .with_context(|| format!("set session mode config option to '{requested}'"))?;
            state.lock().update_options(resp.config_options);
        }
        ModeRequest::Mode(req) => {
            let mode_id = req.mode_id.clone();
            cx.send_request(req)
                .block_task()
                .await
                .with_context(|| format!("set session mode to '{requested}'"))?;
            state.lock().update_current_mode(mode_id);
        }
    }
    Ok(true)
}

pub async fn apply_model(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    model: &str,
    state: &parking_lot::Mutex<SessionConfigState>,
) -> Result<bool> {
    let plan = {
        let guard = state.lock();
        plan_model_request(session_id, model, &guard)
    };
    let Some(req) = plan else {
        tracing::debug!(model, "agent does not advertise a model config option; skipping");
        return Ok(false);
    };
    let resp = cx
        .send_request(req)
        .block_task()
        .await
        .with_context(|| format!("set session model to '{model}'"))?;
    state.lock().update_options(resp.config_options);
    Ok(true)
}

/// Apply an effort level; returns the exact value ID sent if the option was advertised.
pub async fn apply_effort(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    level: &str,
    state: &parking_lot::Mutex<SessionConfigState>,
) -> Result<Option<String>> {
    let plan = {
        let guard = state.lock();
        plan_effort_request(level, &guard)
    };
    let Some((config_id, value)) = plan else {
        tracing::debug!(effort = level, "agent does not advertise a matching effort option; skipping");
        return Ok(None);
    };
    let req = SetSessionConfigOptionRequest::new(
        session_id.clone(),
        config_id,
        SessionConfigOptionValue::value_id(value.clone()),
    );
    let resp = cx
        .send_request(req)
        .block_task()
        .await
        .with_context(|| format!("set session effort to '{value}'"))?;
    state.lock().update_options(resp.config_options);
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{SessionConfigSelectOption, SessionMode};

    fn select_opt(id: &str, category: Option<SessionConfigOptionCategory>, current: &str, values: &[&str]) -> SessionConfigOption {
        let options: Vec<SessionConfigSelectOption> = values
            .iter()
            .map(|v| SessionConfigSelectOption::new((*v).to_string(), *v))
            .collect();
        let mut opt = SessionConfigOption::select(id.to_string(), id, current.to_string(), options);
        opt.category = category;
        opt
    }

    #[test]
    fn mode_prefers_config_option_and_normalizes_aliases() {
        let sid = SessionId::new("s1");
        let state = SessionConfigState::from_new_session(
            vec![select_opt("mode", Some(SessionConfigOptionCategory::Mode), "default", &["default", "acceptEdits", "auto"])],
            Some(SessionModeState::new("default", vec![SessionMode::new("acceptEdits", "Accept Edits")])),
        );
        let req = plan_mode_request(&sid, "accept-edits", &state).expect("mode config option");
        match req {
            ModeRequest::ConfigOption(r) => {
                assert_eq!(r.config_id.0.as_ref(), "mode");
                assert_eq!(r.value.as_value_id().unwrap().0.as_ref(), "acceptEdits");
            }
            ModeRequest::Mode(_) => panic!("expected config option"),
        }
    }

    #[test]
    fn mode_falls_back_to_legacy_session_modes() {
        let sid = SessionId::new("s1");
        let state = SessionConfigState::from_new_session(
            vec![],
            Some(SessionModeState::new(
                "default",
                vec![SessionMode::new("default", "Default"), SessionMode::new("acceptEdits", "Accept Edits")],
            )),
        );
        let req = plan_mode_request(&sid, "accept-edits", &state).expect("legacy mode");
        match req {
            ModeRequest::Mode(r) => assert_eq!(r.mode_id.0.as_ref(), "acceptEdits"),
            ModeRequest::ConfigOption(_) => panic!("expected legacy mode request"),
        }
    }

    #[test]
    fn effort_maps_max_with_fallback_order_and_skips_unadvertised() {
        let agy_state = SessionConfigState::from_new_session(
            vec![select_opt(
                "thought_level",
                Some(SessionConfigOptionCategory::ThoughtLevel),
                "medium",
                &["low", "medium", "high", "xhigh"],
            )],
            None,
        );
        assert_eq!(
            plan_effort_request("max", &agy_state),
            Some((SessionConfigId::new("thought_level"), "xhigh".to_string()))
        );
        assert_eq!(
            plan_effort_request("low", &agy_state),
            Some((SessionConfigId::new("thought_level"), "low".to_string()))
        );

        let claude_state = SessionConfigState::from_new_session(
            vec![select_opt("effort", None, "medium", &["low", "medium", "high"])],
            None,
        );
        assert_eq!(
            plan_effort_request("max", &claude_state),
            Some((SessionConfigId::new("effort"), "high".to_string()))
        );

        let none_state = SessionConfigState::default();
        assert_eq!(plan_effort_request("high", &none_state), None);
    }
}
