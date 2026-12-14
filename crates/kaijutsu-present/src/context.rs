//! The connected kernel and the model slot of the context on screen.

use kaijutsu_types::{ContextHud, KernelId, Status};

/// A roster can show an admitted turn before its first block or a running
/// block outside a turn. Neither signal alone authorizes an interrupt.
pub fn active(status: Status, hud: &ContextHud) -> bool {
    status == Status::Running || hud.turn_in_flight
}

pub fn kernel_label(id: KernelId) -> String {
    format!("kernel {}", id.short())
}

/// A model name may itself contain a slash. The backend is a separate field.
pub fn model_route(backend: &str, model: &str, effort: Option<&str>) -> Option<String> {
    if model.is_empty() {
        return None;
    }
    let mut route = if backend.is_empty() { model.to_string() } else { format!("{backend}/{model}") };
    if let Some(level) = effort.filter(|level| !level.is_empty()) {
        route.push_str(" (");
        route.push_str(level);
        route.push(')');
    }
    Some(route)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_route_omits_missing_models_and_keeps_namespaces() {
        assert_eq!(model_route("gateway", "", Some("medium")), None);
        assert_eq!(model_route("", "org/model", None).as_deref(), Some("org/model"));
        assert_eq!(model_route("gateway", "org/model", Some("none")).as_deref(), Some("gateway/org/model (none)"));
    }
}
