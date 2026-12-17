//! Ask authorization predicates shared by kaijutsu's clients.
//!
//! Each flag comes directly from [`kaijutsu_types::AskSummary`]; clients derive
//! no authorization of their own, and the kernel stays authoritative if an ask
//! changes while a control is on screen.

use kaijutsu_types::{AskSummary, PrincipalId};

/// Which actions a viewer may take on one ask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Offer {
    /// The viewer is the assigned reviewer (allow once / deny).
    pub review: bool,
    /// A standing rule can be learned (`allow always`). A drift ask has none.
    pub always: bool,
    /// A standing rule for the performer can be learned (shell program present).
    pub remember: bool,
    /// The viewer may hand the ask on to another reviewer.
    pub escalate: bool,
    /// The viewer (lineage root) may take over the ask.
    pub take_over: bool,
}

impl Offer {
    /// The actions `me` has on `summary`; none when the viewer is unknown.
    pub fn of(summary: &AskSummary, me: Option<PrincipalId>) -> Self {
        let Some(me) = me else {
            return Self::default();
        };
        Self {
            review: summary.answerable_by(me),
            always: summary.can_remember(me),
            remember: summary.can_remember_for_character(me),
            escalate: summary.can_escalate(me),
            take_over: summary.can_take_over(me),
        }
    }

    /// Whether the viewer has any action available on this ask.
    pub fn any(self) -> bool {
        self.review || self.always || self.remember || self.escalate || self.take_over
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{AskOrigin, AskStatus, PrincipalRef};

    fn pref(id: PrincipalId, name: &str) -> PrincipalRef {
        PrincipalRef {
            id,
            name: name.into(),
        }
    }

    fn base_ask(reviewer: PrincipalId, lineage_root: PrincipalId) -> AskSummary {
        AskSummary {
            request_id: "ask-1".into(),
            status: AskStatus::Pending,
            origin: AskOrigin::ShellGate,
            context_id: None,
            description: "run cmd".into(),
            statements: vec!["echo hi".into()],
            requester: None,
            performer: Some(pref(PrincipalId::new(), "kohai")),
            reviewer: Some(pref(reviewer, "reviewer")),
            created_at_ms: 0,
            decided_at_ms: None,
            tool_call_block_id: None,
            lineage_root: Some(pref(lineage_root, "console")),
            has_exec_source: true,
        }
    }

    #[test]
    fn unknown_viewer_gets_empty_offer() {
        let rev = PrincipalId::new();
        let root = PrincipalId::new();
        let offer = Offer::of(&base_ask(rev, root), None);
        assert_eq!(offer, Offer::default());
        assert!(!offer.any());
    }

    #[test]
    fn assigned_reviewer_on_shell_ask_can_review_remember_and_escalate() {
        let rev = PrincipalId::new();
        let root = PrincipalId::new();
        let offer = Offer::of(&base_ask(rev, root), Some(rev));
        assert!(offer.review);
        assert!(offer.always);
        assert!(offer.remember);
        assert!(offer.escalate);
        assert!(!offer.take_over);
    }

    #[test]
    fn lineage_root_who_is_not_reviewer_can_take_over_only() {
        let rev = PrincipalId::new();
        let root = PrincipalId::new();
        let offer = Offer::of(&base_ask(rev, root), Some(root));
        assert!(!offer.review);
        assert!(offer.take_over);
        assert!(offer.any());
    }

    #[test]
    fn drift_ask_cannot_learn_standing_rules() {
        let rev = PrincipalId::new();
        let mut ask = base_ask(rev, rev);
        ask.origin = AskOrigin::Drift;
        ask.has_exec_source = false;
        let offer = Offer::of(&ask, Some(rev));
        assert!(offer.review);
        assert!(!offer.always);
        assert!(!offer.remember);
    }
}
