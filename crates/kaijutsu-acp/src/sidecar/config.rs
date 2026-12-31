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
    pub(super) agy_session_id: Option<SessionId>,
    required_model: Option<RequiredModel>,
}

#[derive(Debug, Clone)]
struct RequiredModel {
    selector: SessionConfigId,
    model: String,
    confirmed: bool,
    first_conflict: Option<String>,
}

impl SessionConfigState {
    pub fn from_new_session(
        config_options: Vec<SessionConfigOption>,
        modes: Option<SessionModeState>,
    ) -> Self {
        Self { config_options, modes, ..Self::default() }
    }

    pub fn update_options(&mut self, config_options: Vec<SessionConfigOption>) {
        // A delayed setter reply must not erase a conflicting notification.
        if let Some(pin) = &mut self.required_model
            && pin.first_conflict.is_none()
            && let Err(error) = confirmed_model(&config_options, &pin.model, Some(&pin.selector))
        {
            pin.first_conflict = Some(error.to_string());
        }
        self.config_options = config_options;
    }

    fn arm_required_model(&mut self, session_id: &SessionId, model: &str) -> Result<Option<SetSessionConfigOptionRequest>> {
        anyhow::ensure!(self.required_model.is_none(), "session model is already pinned");
        let (selector, request) = plan_required_model(session_id, model, &self.config_options)?;
        self.required_model = Some(RequiredModel {
            selector: selector.clone(),
            model: model.to_string(),
            confirmed: request.is_none(),
            first_conflict: None,
        });
        Ok(request)
    }

    fn confirm_required_model(&mut self, options: Vec<SessionConfigOption>) -> Result<()> {
        self.update_options(options);
        let pin = self.required_model.as_mut().context("session model is not pinned")?;
        pin.check_conflict()?;
        pin.confirmed = true;
        Ok(())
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

fn is_model_option(opt: &SessionConfigOption) -> bool {
    opt.id.0.as_ref() == "model"
        || matches!(opt.category, Some(SessionConfigOptionCategory::Model))
}

fn find_model_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    options.iter().find(|opt| is_model_option(opt))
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

fn advertised_model<'a>(options: &'a [SessionConfigOption], model: &str) -> Result<(&'a SessionConfigId, &'a str)> {
    let mut candidates = options.iter().filter(|opt| is_model_option(opt));
    let option = candidates.next().context("agent did not advertise a model selector")?;
    anyhow::ensure!(
        candidates.next().is_none() && options.iter().filter(|opt| opt.id == option.id).count() == 1,
        "agent advertised ambiguous model selectors"
    );
    let SessionConfigKind::Select(select) = &option.kind else {
        anyhow::bail!("agent's model option is not a selector");
    };
    let values = select_value_ids(&select.options);
    let current: &str = select.current_value.0.as_ref();
    let id: &str = option.id.0.as_ref();
    anyhow::ensure!(
        !model.is_empty() && values.contains(&model),
        "agent did not advertise model ID '{model}'; selector '{id}' reports '{current}'; advertised IDs: {values:?}"
    );
    Ok((&option.id, current))
}

fn model_request(session_id: &SessionId, config_id: &SessionConfigId, model: &str) -> SetSessionConfigOptionRequest {
    SetSessionConfigOptionRequest::new(
        session_id.clone(),
        config_id.clone(),
        SessionConfigOptionValue::value_id(model.to_string()),
    )
}

fn plan_required_model<'a>(
    session_id: &SessionId,
    model: &str,
    options: &'a [SessionConfigOption],
) -> Result<(&'a SessionConfigId, Option<SetSessionConfigOptionRequest>)> {
    let (config_id, current) = advertised_model(options, model)?;
    Ok((config_id, (current != model).then(|| model_request(session_id, config_id, model))))
}

/// Plan an exact advertised model change. An already selected ID needs no request.
pub fn plan_model_request(
    session_id: &SessionId,
    model: &str,
    state: &SessionConfigState,
) -> Result<Option<SetSessionConfigOptionRequest>> {
    plan_required_model(session_id, model, &state.config_options).map(|(_, request)| request)
}

fn confirmed_model<'a>(
    options: &'a [SessionConfigOption],
    model: &str,
    expected_selector: Option<&SessionConfigId>,
) -> Result<&'a str> {
    let (selector, current) = advertised_model(options, model)?;
    if let Some(expected) = expected_selector {
        let previous_id: &str = expected.0.as_ref();
        let observed_id: &str = selector.0.as_ref();
        anyhow::ensure!(
            selector == expected,
            "agent changed the model selector from '{previous_id}' to '{observed_id}'; requested model ID '{model}', observed '{current}'"
        );
    }
    anyhow::ensure!(current == model, "agent reports current model ID '{current}', expected '{model}'");
    Ok(current)
}

impl RequiredModel {
    fn check_conflict(&self) -> Result<()> {
        if let Some(conflict) = &self.first_conflict {
            anyhow::bail!("{conflict}");
        }
        Ok(())
    }
}

/// Verify the pinned selector and current model before admitting work. Return its exact ID.
pub fn require_current_model(state: &parking_lot::Mutex<SessionConfigState>, model: &str) -> Result<String> {
    let state = state.lock();
    let pin = state.required_model.as_ref().context("session model is not pinned")?;
    pin.check_conflict()?;
    anyhow::ensure!(pin.model == model, "requested model ID '{model}' differs from pinned ID '{}'", pin.model);
    anyhow::ensure!(pin.confirmed, "agent did not confirm model ID '{model}'");
    Ok(confirmed_model(&state.config_options, model, Some(&pin.selector))?.to_string())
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
        // Non-AGY callers keep their previous best-effort behavior.
        find_model_option(&guard.config_options).map(|opt| model_request(session_id, &opt.id, model))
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

/// Select an exact model ID and require the set reply to confirm it on the same selector.
pub async fn apply_required_model(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    model: &str,
    state: &parking_lot::Mutex<SessionConfigState>,
) -> Result<()> {
    let request = state.lock().arm_required_model(session_id, model)?;
    let Some(request) = request else { return Ok(()) };
    let response = cx
        .send_request(request)
        .block_task()
        .await
        .with_context(|| format!("set session model to '{model}'"))?;
    state.lock().confirm_required_model(response.config_options)
        .with_context(|| format!("agent did not confirm model ID '{model}'"))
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

    fn model_state(current: &str) -> SessionConfigState {
        let options = vec![
            SessionConfigSelectOption::new("variant-a".to_string(), "Variant A"),
            SessionConfigSelectOption::new("variant-b".to_string(), "Variant B"),
        ];
        let mut option = SessionConfigOption::select("runtime_model".to_string(), "Model", current.to_string(), options);
        option.category = Some(SessionConfigOptionCategory::Model);
        SessionConfigState::from_new_session(vec![option], None)
    }

    #[test]
    fn model_plan_accepts_only_an_exact_advertised_id() {
        let sid = SessionId::new("s1");
        let state = model_state("variant-a");
        let request = plan_model_request(&sid, "variant-b", &state).unwrap().expect("advertised model change");
        assert_eq!(request.config_id.0.as_ref(), "runtime_model");
        assert_eq!(request.value.as_value_id().unwrap().0.as_ref(), "variant-b");
        for not_an_id in ["Variant B", "VARIANT-B", "variant-b ", "variant-c"] {
            assert!(plan_model_request(&sid, not_an_id, &state).is_err(), "unadvertised value '{not_an_id}' must be refused");
        }
    }

    #[test]
    fn required_model_refuses_two_eligible_selectors_in_either_order() {
        let sid = SessionId::new("s1");
        for (current, requested) in [("variant-a", "variant-b"), ("variant-b", "variant-b")] {
            let mut state = model_state(current);
            state.config_options.push(select_opt("model", None, current, &["variant-a", "variant-b"]));
            for reverse in [false, true] {
                assert!(
                    plan_model_request(&sid, requested, &state).is_err(),
                    "ambiguous model selectors: current={current}, requested={requested}, reversed={reverse}"
                );
                state.config_options.reverse();
            }
        }
    }

    #[test]
    fn model_plan_skips_an_already_selected_id() {
        let sid = SessionId::new("s1");
        assert!(plan_model_request(&sid, "variant-b", &model_state("variant-b")).unwrap().is_none());
    }

    #[test]
    fn required_model_guard_checks_the_latest_advertised_current_id() {
        let sid = SessionId::new("s1");
        for options in [
            model_state("variant-a").config_options,
            vec![select_opt("runtime_model", Some(SessionConfigOptionCategory::Model), "variant-b", &["variant-a"])],
            vec![],
        ] {
            let state = parking_lot::Mutex::new(model_state("variant-b"));
            assert!(state.lock().arm_required_model(&sid, "variant-b").unwrap().is_none());
            assert_eq!(require_current_model(&state, "variant-b").unwrap(), "variant-b");
            state.lock().update_options(options);
            assert!(require_current_model(&state, "variant-b").is_err());
        }
    }

    #[test]
    fn required_model_conflict_survives_a_matching_set_reply() {
        let sid = SessionId::new("s1");
        for (options, details) in [
            (model_state("variant-a").config_options, ["variant-a", "variant-b"]),
            (vec![select_opt("model", None, "variant-b", &["variant-b"])], ["runtime_model", "'model'"]),
        ] {
            let state = parking_lot::Mutex::new(model_state("variant-a"));
            assert!(state.lock().arm_required_model(&sid, "variant-b").unwrap().is_some());
            state.lock().update_options(options);
            assert!(state.lock().confirm_required_model(model_state("variant-b").config_options).is_err());
            state.lock().update_options(model_state("variant-b").config_options);
            let error = require_current_model(&state, "variant-b").unwrap_err().to_string();
            assert!(details.iter().all(|detail| error.contains(*detail)), "{error}");
        }
    }

    #[test]
    fn model_confirmation_must_name_the_same_selector() {
        let state = model_state("variant-b");
        assert_eq!(confirmed_model(&state.config_options, "variant-b", Some(&SessionConfigId::new("runtime_model"))).unwrap(), "variant-b");
        assert!(confirmed_model(&state.config_options, "variant-b", Some(&SessionConfigId::new("model"))).is_err());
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
