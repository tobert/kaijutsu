//! UnifiedPush (`ntfy`) notification payload parsing and deep-link routing.
//!
//! Notifications are content-free by default (`summary: None`), carrying only
//! an opaque reference and category so raw conversation text and tool output
//! do not travel over push relays. Approvals stay authenticated in-app.

use serde::{Deserialize, Serialize};

/// Supported UnifiedPush payload schema version.
pub const NOTIFY_PAYLOAD_VERSION: u32 = 1;

/// Urgency level mapped onto Android notification channels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyPriority {
    Low,
    #[default]
    Default,
    High,
    Urgent,
}

/// Intentional notification payload published by `kaijutsu-notify` to `ntfy`
/// and delivered to Kaijutsu Android via UnifiedPush.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyPayload {
    pub v: u32,
    pub kind: String,
    #[serde(default = "default_category")]
    pub category: String,
    pub context_id: String,
    #[serde(default)]
    pub context_label: Option<String>,
    pub sender: String,
    #[serde(default)]
    pub ref_id: Option<String>,
    pub title: String,
    /// `None` by default (content-free notifications).
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub priority: NotifyPriority,
    /// Optional ask ID if this notification points to a pending ledger ask.
    /// Opening it navigates into the authenticated in-app Ledger screen.
    #[serde(default)]
    pub ask_id: Option<String>,
}

fn default_category() -> String {
    "attention".to_string()
}

impl NotifyPayload {
    /// Deep-link URI for Android intent routing (`kaijutsu://ask/<id>` or
    /// `kaijutsu://context/<id>`).
    pub fn deep_link_uri(&self) -> String {
        if let Some(ask_id) = self.ask_id.as_deref().filter(|s| !s.is_empty()) {
            format!("kaijutsu://ask/{ask_id}")
        } else {
            format!("kaijutsu://context/{}", self.context_id)
        }
    }

    /// Display body when rendering the Android notification. Keeps content-free
    /// payloads clear without leaking raw transcript text.
    pub fn display_body(&self) -> String {
        if let Some(summary) = self.summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return summary.to_string();
        }
        let target = self
            .context_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.context_id);
        if self.ask_id.is_some() {
            format!("{} requested review in {}", self.sender, target)
        } else {
            format!("{} pinged you in {}", self.sender, target)
        }
    }
}

/// Parse and validate a UnifiedPush JSON payload from `ntfy`.
pub fn parse_notify_payload(raw: &str) -> Result<NotifyPayload, String> {
    let payload: NotifyPayload =
        serde_json::from_str(raw).map_err(|e| format!("invalid notify payload JSON: {e}"))?;
    if payload.v != NOTIFY_PAYLOAD_VERSION {
        return Err(format!(
            "unsupported notify payload version {} (expected {})",
            payload.v, NOTIFY_PAYLOAD_VERSION
        ));
    }
    if payload.context_id.trim().is_empty() {
        return Err("notify payload missing context_id".into());
    }
    if payload.sender.trim().is_empty() {
        return Err("notify payload missing sender".into());
    }
    if payload.title.trim().is_empty() {
        return Err("notify payload missing title".into());
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_free_drift_notify_payload() {
        let json = r#"{
            "v": 1,
            "kind": "drift_notify",
            "category": "attention",
            "context_id": "01a27f57-4d4e-71b0-8f16-b43e9373ec94",
            "context_label": "astra",
            "sender": "astra",
            "ref_id": "block-42",
            "title": "Astra",
            "summary": null,
            "priority": "default"
        }"#;
        let payload = parse_notify_payload(json).expect("valid payload");
        assert_eq!(payload.summary, None);
        assert_eq!(
            payload.deep_link_uri(),
            "kaijutsu://context/01a27f57-4d4e-71b0-8f16-b43e9373ec94"
        );
        assert_eq!(payload.display_body(), "astra pinged you in astra");
    }

    #[test]
    fn ask_payload_deep_links_into_in_app_ledger() {
        let json = r#"{
            "v": 1,
            "kind": "drift_notify",
            "context_id": "ctx-1",
            "context_label": "astra",
            "sender": "astra",
            "title": "Review needed",
            "priority": "high",
            "ask_id": "ask-99"
        }"#;
        let payload = parse_notify_payload(json).expect("valid ask payload");
        assert_eq!(payload.deep_link_uri(), "kaijutsu://ask/ask-99");
        assert_eq!(payload.priority, NotifyPriority::High);
    }

    #[test]
    fn rejects_unknown_schema_version_loudly() {
        let json = r#"{
            "v": 99,
            "kind": "drift_notify",
            "context_id": "ctx-1",
            "sender": "astra",
            "title": "Astra"
        }"#;
        let err = parse_notify_payload(json).expect_err("must reject unknown version");
        assert!(err.contains("99"));
    }
}
