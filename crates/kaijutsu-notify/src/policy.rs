//! Notification filtering, header parsing, coalescing, quiet hours, and
//! content-free UnifiedPush payload construction.
//!
//! Pure over inputs so every invariant is unit-testable without a kernel or
//! network:
//! - Only `BlockKind::Drift` with `DriftKind::Notification` passes.
//! - Content-free by default (`summary: None`).
//! - Exact `block_id` dedupe + per-`(context, sender)` coalescing window.
//! - Local-time quiet hours (including overnight spans such as `22:00..07:00`).
//! - Runtime disable-switch file checked before every publish.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use chrono::{NaiveTime, Timelike};
use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContextId, DriftKind};
use serde::{Deserialize, Serialize};

/// Schema version matching `kaijutsu_android_core::NOTIFY_PAYLOAD_VERSION`.
pub const PAYLOAD_VERSION: u32 = 1;

/// Priority parsed from a notification drift header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    #[default]
    Default,
    High,
    Urgent,
}

impl Priority {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "high" => Self::High,
            "urgent" => Self::Urgent,
            _ => Self::Default,
        }
    }
}

/// Wire JSON payload published to `ntfy` / UnifiedPush (v1 contract).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedPushPayload {
    pub v: u32,
    pub kind: String,
    pub category: String,
    pub context_id: String,
    pub context_label: Option<String>,
    pub sender: String,
    pub ref_id: Option<String>,
    pub title: String,
    pub summary: Option<String>,
    pub priority: Priority,
    pub ask_id: Option<String>,
}

/// Parsed `[notify ...]` metadata from the first line of a notification drift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNotifyBlock {
    pub priority: Priority,
    pub category: String,
    pub ask_id: Option<String>,
    pub title: Option<String>,
    pub body: String,
}

/// Parse optional `[notify priority=... category=... ask=... title=...]` header.
pub fn parse_notify_content(raw: &str) -> ParsedNotifyBlock {
    let mut priority = Priority::Default;
    let mut category = "attention".to_string();
    let mut ask_id = None;
    let mut title = None;

    let mut lines = raw.splitn(2, '\n');
    let first = lines.next().unwrap_or("");
    let rest = lines.next();

    if let Some(inner) = first
        .trim()
        .strip_prefix("[notify ")
        .and_then(|s| s.strip_suffix(']'))
    {
        // `title=` may contain spaces, so parse it last when present.
        let (head, title_part) = match inner.find("title=") {
            Some(idx) => (&inner[..idx], Some(inner[idx + 6..].trim())),
            None => (inner, None),
        };
        if let Some(t) = title_part.filter(|s| !s.is_empty()) {
            title = Some(t.to_string());
        }
        for tok in head.split_whitespace() {
            if let Some(v) = tok.strip_prefix("priority=") {
                priority = Priority::parse(v);
            } else if let Some(v) = tok.strip_prefix("category=") {
                if !v.is_empty() {
                    category = v.to_string();
                }
            } else if let Some(v) = tok.strip_prefix("ask=")
                && !v.is_empty()
            {
                ask_id = Some(v.to_string());
            }
        }
        ParsedNotifyBlock {
            priority,
            category,
            ask_id,
            title,
            body: rest.unwrap_or("").trim().to_string(),
        }
    } else {
        ParsedNotifyBlock {
            priority,
            category,
            ask_id,
            title,
            body: raw.trim().to_string(),
        }
    }
}

/// Inclusive-start, exclusive-end local-time quiet window (e.g. `22:00`..`07:00`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    pub start_minute: u16,
    pub end_minute: u16,
}

impl QuietHours {
    pub fn parse(start_hhmm: &str, end_hhmm: &str) -> Result<Self, String> {
        let start = NaiveTime::parse_from_str(start_hhmm.trim(), "%H:%M")
            .map_err(|e| format!("invalid quiet start '{start_hhmm}' (expected HH:MM): {e}"))?;
        let end = NaiveTime::parse_from_str(end_hhmm.trim(), "%H:%M")
            .map_err(|e| format!("invalid quiet end '{end_hhmm}' (expected HH:MM): {e}"))?;
        Ok(Self {
            start_minute: (start.hour() * 60 + start.minute()) as u16,
            end_minute: (end.hour() * 60 + end.minute()) as u16,
        })
    }

    pub fn contains_minute(self, minute_of_day: u16) -> bool {
        if self.start_minute == self.end_minute {
            return false;
        }
        if self.start_minute < self.end_minute {
            minute_of_day >= self.start_minute && minute_of_day < self.end_minute
        } else {
            // Overnight window (e.g. 22:00..07:00).
            minute_of_day >= self.start_minute || minute_of_day < self.end_minute
        }
    }
}

/// Operator policy for `kaijutsu-notify`. Destination is fixed outside agent
/// control and never read from block content.
#[derive(Debug, Clone)]
pub struct NotifyPolicy {
    pub enabled: bool,
    pub disable_file: Option<PathBuf>,
    pub include_summary: bool,
    pub coalesce_window: Duration,
    pub quiet_hours: Option<QuietHours>,
    pub quiet_suppress_urgent: bool,
    /// Optional target context filter (only forward notification drifts landing
    /// in this context). `None` forwards notification drifts in any context.
    pub target_context: Option<ContextId>,
}

impl Default for NotifyPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            disable_file: None,
            include_summary: false,
            coalesce_window: Duration::from_secs(30),
            quiet_hours: None,
            quiet_suppress_urgent: false,
            target_context: None,
        }
    }
}

/// Why a candidate event was dropped or forwarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterDecision {
    Publish(UnifiedPushPayload),
    Skip(&'static str),
}

const MAX_SEEN_BLOCKS: usize = 4096;

/// Stateful policy gate enforcing dedupe, coalescing, quiet hours, and kill switch.
pub struct PolicyGate {
    policy: NotifyPolicy,
    seen_blocks: HashSet<BlockId>,
    seen_order: VecDeque<BlockId>,
    last_sent_ms: HashMap<(ContextId, String), u64>,
}

impl PolicyGate {
    pub fn new(policy: NotifyPolicy) -> Self {
        Self {
            policy,
            seen_blocks: HashSet::new(),
            seen_order: VecDeque::new(),
            last_sent_ms: HashMap::new(),
        }
    }

    /// Pure policy evaluation that does NOT mutate dedupe/coalesce state yet.
    /// Call [`Self::commit_published`] after the HTTP publish succeeds so a
    /// transient failure neither drops the block from retry nor suppresses the
    /// next page in the coalesce window.
    pub fn prepare(
        &self,
        context_id: ContextId,
        context_label: Option<String>,
        sender_name: String,
        block: &BlockSnapshot,
        now_ms: u64,
        local_minute_of_day: u16,
    ) -> FilterDecision {
        if block.kind != BlockKind::Drift || block.drift_kind != Some(DriftKind::Notification) {
            return FilterDecision::Skip("not_notification_drift");
        }
        // A held (Pending) or excluded notification is console correspondence
        // awaiting a person, not a sender-directed page. Checked before dedupe
        // and coalesce so it neither pages nor consumes their state.
        if block.is_held_drift() || block.excluded {
            return FilterDecision::Skip("held_or_excluded_drift");
        }
        if !self.policy.enabled {
            return FilterDecision::Skip("disabled_in_config");
        }
        if self
            .policy
            .disable_file
            .as_ref()
            .is_some_and(|p| p.exists())
        {
            return FilterDecision::Skip("disable_file_present");
        }
        if let Some(target) = self.policy.target_context
            && target != context_id
        {
            return FilterDecision::Skip("context_filtered");
        }
        if self.seen_blocks.contains(&block.id) {
            return FilterDecision::Skip("duplicate_block");
        }

        let parsed = parse_notify_content(&block.content);

        if let Some(qh) = self.policy.quiet_hours
            && qh.contains_minute(local_minute_of_day)
            && (self.policy.quiet_suppress_urgent || parsed.priority != Priority::Urgent)
        {
            return FilterDecision::Skip("quiet_hours");
        }

        let coalesce_ms = self.policy.coalesce_window.as_millis() as u64;
        let key = (context_id, sender_name.clone());
        if coalesce_ms > 0
            && parsed.priority != Priority::Urgent
            && let Some(&prev_ms) = self.last_sent_ms.get(&key)
            && now_ms.saturating_sub(prev_ms) < coalesce_ms
        {
            return FilterDecision::Skip("coalesced");
        }

        let title = parsed.title.unwrap_or_else(|| sender_name.clone());
        let summary = if self.policy.include_summary && !parsed.body.is_empty() {
            Some(parsed.body.chars().take(160).collect())
        } else {
            None
        };

        FilterDecision::Publish(UnifiedPushPayload {
            v: PAYLOAD_VERSION,
            kind: "drift_notify".to_string(),
            category: parsed.category,
            context_id: context_id.to_string(),
            context_label,
            sender: sender_name,
            ref_id: Some(block.id.to_key()),
            title,
            summary,
            priority: parsed.priority,
            ask_id: parsed.ask_id,
        })
    }

    /// Record a successfully published notification in the bounded dedupe ring
    /// and (for non-urgent pages) update the coalesce timestamp.
    pub fn commit_published(
        &mut self,
        block_id: BlockId,
        context_id: ContextId,
        sender_name: String,
        priority: Priority,
        now_ms: u64,
    ) {
        if self.seen_blocks.insert(block_id) {
            self.seen_order.push_back(block_id);
            while self.seen_order.len() > MAX_SEEN_BLOCKS {
                if let Some(oldest) = self.seen_order.pop_front() {
                    self.seen_blocks.remove(&oldest);
                }
            }
        }
        if priority != Priority::Urgent {
            self.last_sent_ms.insert((context_id, sender_name), now_ms);
        }
    }

    /// Evaluate and immediately commit (convenience for synchronous tests).
    pub fn evaluate(
        &mut self,
        context_id: ContextId,
        context_label: Option<String>,
        sender_name: String,
        block: &BlockSnapshot,
        now_ms: u64,
        local_minute_of_day: u16,
    ) -> FilterDecision {
        let decision = self.prepare(
            context_id,
            context_label,
            sender_name.clone(),
            block,
            now_ms,
            local_minute_of_day,
        );
        if let FilterDecision::Publish(ref payload) = decision {
            self.commit_published(block.id, context_id, sender_name, payload.priority, now_ms);
        }
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{PrincipalId, Role, Status};

    fn notif_block(ctx: ContextId, seq: u64, content: &str) -> BlockSnapshot {
        let mut b = BlockSnapshot::text(
            BlockId::new(ctx, PrincipalId::new(), seq),
            None,
            Role::System,
            content,
        );
        b.kind = BlockKind::Drift;
        b.drift_kind = Some(DriftKind::Notification);
        b
    }

    /// Held (Pending), dismissed/denied (excluded) and ask-linked
    /// notifications never page, and the guard runs before dedupe or
    /// coalescing.
    #[test]
    fn held_and_excluded_notifications_skip_before_dedupe_and_coalesce() {
        let ctx = ContextId::new();
        let mut gate = PolicyGate::new(NotifyPolicy::default());
        let mut held = notif_block(
            ctx,
            1,
            "[notify priority=urgent category=review ask=ask-7 title=Astra]\nSecret transcript line",
        );
        held.status = Status::Pending;
        held.excluded = true;
        assert_eq!(
            gate.evaluate(ctx, Some("console".into()), "astra".into(), &held, 1_000, 600),
            FilterDecision::Skip("held_or_excluded_drift"),
            "a held notification with sender ask metadata must not page"
        );

        let mut denied = held.clone();
        denied.status = Status::Done;
        assert_eq!(
            gate.evaluate(ctx, Some("console".into()), "astra".into(), &denied, 1_500, 600),
            FilterDecision::Skip("held_or_excluded_drift"),
            "a denied/excluded notification must not page even when replayed"
        );

        let eligible = notif_block(ctx, 2, "ordinary notification");
        assert!(matches!(
            gate.evaluate(ctx, None, "astra".into(), &eligible, 2_000, 600),
            FilterDecision::Publish(_)
        ));
        let mut same_id_held = eligible.clone();
        same_id_held.status = Status::Pending;
        same_id_held.excluded = true;
        assert_eq!(
            gate.evaluate(ctx, None, "astra".into(), &same_id_held, 2_500, 600),
            FilterDecision::Skip("held_or_excluded_drift"),
            "the held guard runs before duplicate_block"
        );
        let mut same_id_excluded = eligible.clone();
        same_id_excluded.status = Status::Done;
        same_id_excluded.excluded = true;
        assert_eq!(
            gate.evaluate(ctx, None, "astra".into(), &same_id_excluded, 2_600, 600),
            FilterDecision::Skip("held_or_excluded_drift"),
            "the excluded guard runs before duplicate_block"
        );

        let mut coalescing = PolicyGate::new(NotifyPolicy {
            coalesce_window: Duration::from_secs(30),
            ..NotifyPolicy::default()
        });
        let held_attempt = notif_block(ctx, 3, "held attempt");
        let mut held_attempt = held_attempt;
        held_attempt.status = Status::Pending;
        held_attempt.excluded = true;
        assert_eq!(
            coalescing.evaluate(ctx, None, "astra".into(), &held_attempt, 10_000, 600),
            FilterDecision::Skip("held_or_excluded_drift")
        );
        let eligible_next = notif_block(ctx, 4, "next eligible");
        assert!(
            matches!(
                coalescing.evaluate(ctx, None, "astra".into(), &eligible_next, 11_000, 600),
                FilterDecision::Publish(_)
            ),
            "a skipped held notification must not consume the coalesce window"
        );
    }

    #[test]
    fn content_free_by_default_and_roundtrips_with_android_parser() {
        let ctx = ContextId::new();
        let b = notif_block(
            ctx,
            1,
            "[notify priority=high category=review ask=ask-7 title=Astra]\nSecret transcript line",
        );
        let mut gate = PolicyGate::new(NotifyPolicy::default());
        let FilterDecision::Publish(payload) =
            gate.evaluate(ctx, Some("console".into()), "astra".into(), &b, 1_000, 600)
        else {
            panic!("expected Publish");
        };
        assert_eq!(payload.summary, None, "must stay content-free by default");
        assert_eq!(payload.priority, Priority::High);
        assert_eq!(payload.category, "review");
        assert_eq!(payload.ask_id.as_deref(), Some("ask-7"));
        assert_eq!(payload.title, "Astra");

        // Verify byte-for-byte compatibility with `kaijutsu-android-core`.
        let wire = serde_json::to_string(&payload).unwrap();
        let parsed = kaijutsu_android_core::parse_notify_payload(&wire).expect("android accepts");
        assert_eq!(parsed.summary, None);
        assert_eq!(parsed.deep_link_uri(), "kaijutsu://ask/ask-7");
    }

    #[test]
    fn coalesces_bursts_and_deduplicates_replays() {
        let ctx = ContextId::new();
        let b1 = notif_block(ctx, 1, "first");
        let b2 = notif_block(ctx, 2, "second");
        let mut gate = PolicyGate::new(NotifyPolicy {
            coalesce_window: Duration::from_secs(30),
            ..NotifyPolicy::default()
        });

        assert!(matches!(
            gate.evaluate(ctx, None, "astra".into(), &b1, 10_000, 600),
            FilterDecision::Publish(_)
        ));
        assert_eq!(
            gate.evaluate(ctx, None, "astra".into(), &b1, 50_000, 600),
            FilterDecision::Skip("duplicate_block")
        );
        assert_eq!(
            gate.evaluate(ctx, None, "astra".into(), &b2, 20_000, 600),
            FilterDecision::Skip("coalesced")
        );
        let b3 = notif_block(ctx, 3, "after window");
        assert!(matches!(
            gate.evaluate(ctx, None, "astra".into(), &b3, 45_000, 600),
            FilterDecision::Publish(_)
        ));
    }

    #[test]
    fn quiet_hours_suppress_default_but_allow_urgent() {
        let qh = QuietHours::parse("22:00", "07:00").unwrap();
        assert!(qh.contains_minute(23 * 60));
        assert!(qh.contains_minute(2 * 60));
        assert!(!qh.contains_minute(12 * 60));

        let ctx = ContextId::new();
        let normal = notif_block(ctx, 1, "normal");
        let urgent = notif_block(ctx, 2, "[notify priority=urgent]\nUrgent");
        let mut gate = PolicyGate::new(NotifyPolicy {
            quiet_hours: Some(qh),
            ..NotifyPolicy::default()
        });

        assert_eq!(
            gate.evaluate(ctx, None, "astra".into(), &normal, 1_000, 23 * 60),
            FilterDecision::Skip("quiet_hours")
        );
        assert!(matches!(
            gate.evaluate(ctx, None, "astra".into(), &urgent, 2_000, 23 * 60),
            FilterDecision::Publish(_)
        ));
    }

    #[test]
    fn disable_file_silences_notifications_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let disable_path = dir.path().join("notify.disabled");
        std::fs::write(&disable_path, "quiet\n").unwrap();

        let ctx = ContextId::new();
        let b = notif_block(ctx, 1, "hello");
        let mut gate = PolicyGate::new(NotifyPolicy {
            disable_file: Some(disable_path),
            ..NotifyPolicy::default()
        });
        assert_eq!(
            gate.evaluate(ctx, None, "astra".into(), &b, 1_000, 600),
            FilterDecision::Skip("disable_file_present")
        );
    }
}
