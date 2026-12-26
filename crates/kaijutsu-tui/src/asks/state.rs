//! The asks' own state: the card, its arming, the ledger view's rows and
//! cursor, and the kernel work a key asks for.

use std::collections::HashMap;

use kaijutsu_types::{AskDetail, AskVerdict, ContextId, PrincipalId, Remember};

use super::fold::{awaits_reviewer, short_ask};
use super::keys::AskDecision;

pub use kaijutsu_present::asks::Offer;

/// TUI-specific refusal notices for an ask action the viewer's [`Offer`] does
/// not include.
pub trait OfferRefusal {
    /// The status-line notice for a key the viewer does not have on this
    /// ask, or `None` when `decision` is theirs to use.
    fn refusal(&self, decision: AskDecision, request_id: &str) -> Option<String>;
}

impl OfferRefusal for Offer {
    fn refusal(&self, decision: AskDecision, request_id: &str) -> Option<String> {
        let id = short_ask(request_id);
        match decision {
            AskDecision::ViewLedger => None,
            AskDecision::AllowOnce | AskDecision::AllowAlways | AskDecision::Deny if !self.review => {
                Some(awaits_reviewer(request_id))
            }
            AskDecision::AllowForCharacter | AskDecision::AllowForCharacterFamily if !self.review => {
                Some(awaits_reviewer(request_id))
            }
            AskDecision::AllowAlways if !self.always => {
                Some(format!("ask {id} is answered once; it cannot become a standing rule"))
            }
            AskDecision::AllowForCharacter | AskDecision::AllowForCharacterFamily if !self.remember => {
                Some(format!("ask {id} carries no shell program to remember for its performer"))
            }
            AskDecision::Escalate if !self.escalate => {
                Some(format!("ask {id} cannot be escalated by you; only its pending reviewer may"))
            }
            AskDecision::TakeOver if !self.take_over => {
                Some(format!("ask {id} cannot be taken over by you; only the lineage root may take a pending ask"))
            }
            _ => None,
        }
    }
}

/// One row of the ledger view's PENDING section.
pub struct PendingRow {
    pub request_id: String,
    /// Formatted age (`format_age` in `status.rs`'s convention) from
    /// `created_at`, or `None` when the ask has no stamp.
    pub age: Option<String>,
    pub context_label: String,
    pub performer: String,
    pub hook: String,
    pub asker: Option<String>,
    pub reviewer: Option<String>,
    /// The keys the viewer has on this ask.
    pub offer: Offer,
    pub statement: String,
    /// Optional smooshed command gloss from the watched `ToolCall` block.
    pub gloss: Option<String>,
}

/// One row of the ledger view's ANSWERED section.
pub struct AnsweredRow {
    pub request_id: String,
    /// Formatted decision time (`decided_at`), or `None` when the ask has
    /// no stamp.
    pub time: Option<String>,
    pub context_label: String,
    /// Compact decision token (`"once"`, `"always"`, `"char"`, `"session"`,
    /// `"auto"`, `"deny"`, `"cancel"`, `"expired"`, `"abandoned"`), or `None`
    /// when unknown.
    pub decision: Option<String>,
    /// Who decided it — `"user"` for the viewer's own principal, a reviewer's
    /// name (`"senpai"`), `"rule"` for standing-rule auto-allow, or `None`.
    pub principal: Option<String>,
    /// Multi-state redemption indicator for the `R` table column and detail line.
    pub redeemed: RedeemedMark,
    pub statement: String,
    /// Optional smooshed command gloss from the watched `ToolCall` block.
    pub gloss: Option<String>,
}

/// Multi-state redemption status of an answered ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemedMark {
    /// Answer has not been consumed (`—`).
    Never,
    /// Allowed stored command waiting on the approval worker (`W`).
    Queued,
    /// Invocation retired before result publication (`⊘`).
    Retired,
    /// Consumed within `<2s` of decision at `wallclock` (`R` in table).
    At(String),
    /// Consumed `>=2s` after decision (`+4s`, `+2m` in table).
    AtLag { when: String, lag: String },
}

impl RedeemedMark {
    /// Derive the redemption state from a full [`AskDetail`] record.
    pub fn from_detail(detail: &AskDetail) -> Self {
        if let Some(at) = detail.redeemed_at_ms {
            let when = crate::render::wallclock(at.max(0) as u64);
            let lag_ms = detail
                .summary
                .decided_at_ms
                .and_then(|d| u64::try_from(at.saturating_sub(d)).ok())
                .filter(|&ms| ms >= 2_000);
            if let Some(ms) = lag_ms {
                let lag = format!(
                    "+{}",
                    crate::status::format_age(std::time::Duration::from_millis(ms))
                );
                return Self::AtLag { when, lag };
            }
            return Self::At(when);
        }
        if detail.publication_abandoned.is_some() {
            return Self::Retired;
        }
        if detail.exec_source.is_some()
            && detail.summary.status == kaijutsu_types::AskStatus::Allowed
        {
            return Self::Queued;
        }
        Self::Never
    }

    /// Compact 1-to-4 char token for the `ANSWERED` table's `R` column.
    pub(super) fn cell(&self) -> &str {
        match self {
            Self::Never => "—",
            Self::Queued => "W",
            Self::Retired => "⊘",
            Self::At(_) => "R",
            Self::AtLag { lag, .. } => lag.as_str(),
        }
    }

    /// Human-dense clause appended to a decision lifecycle line in detail views.
    pub(super) fn detail_clause(&self, status: &str) -> Option<String> {
        match self {
            Self::At(when) => Some(format!("redeemed {when}")),
            Self::AtLag { when, lag } => Some(format!("redeemed {when} ({lag})")),
            Self::Queued => Some("queued on worker".to_string()),
            Self::Retired => Some("retired before publish".to_string()),
            Self::Never if matches!(status, "allowed" | "denied") => {
                Some("unredeemed".to_string())
            }
            Self::Never => None,
        }
    }
}

/// A pending or answered row, addressed by the ledger view's cursor
/// (`j`/`k`) — the request id is enough to route `Enter`/`a`/`A`/`d` back to
/// the right ask.
pub enum LedgerRow {
    Pending(PendingRow),
    Answered(AnsweredRow),
}

impl LedgerRow {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Pending(r) => &r.request_id,
            Self::Answered(r) => &r.request_id,
        }
    }

    /// The keys the viewer has on this row; none on an answered row.
    pub fn offer(&self) -> Offer {
        match self {
            Self::Pending(row) => row.offer,
            Self::Answered(_) => Offer::default(),
        }
    }

    /// Substring match across every column a filter might target — the id,
    /// context, hook (pending only), gloss, and statement.
    fn matches(&self, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        let needle = needle.to_ascii_lowercase();
        let hay = match self {
            Self::Pending(r) => format!(
                "{} {} {} {} {} {} {}",
                r.request_id,
                r.context_label,
                r.hook,
                r.asker.as_deref().unwrap_or(""),
                r.reviewer.as_deref().unwrap_or(""),
                r.gloss.as_deref().unwrap_or(""),
                r.statement
            ),
            Self::Answered(r) => format!(
                "{} {} {} {} {} {} {}",
                r.request_id,
                r.context_label,
                r.decision.as_deref().unwrap_or(""),
                r.principal.as_deref().unwrap_or(""),
                r.redeemed.cell(),
                r.gloss.as_deref().unwrap_or(""),
                r.statement
            ),
        };
        hay.to_ascii_lowercase().contains(&needle)
    }
}

/// Every row a filter admits, PENDING first then ANSWERED, in the order the
/// caller supplied within each section (oldest pending first, newest
/// answered first), not re-sorted here.
pub fn filtered_rows<'a>(rows: &'a [LedgerRow], filter: &str) -> Vec<&'a LedgerRow> {
    rows.iter().filter(|r| r.matches(filter)).collect()
}

/// The ask card's live state: which ask is showing, and its full record
/// (`get_ask`). [`crate::run`] reads the record for [`super::card_candidate`] and
/// opens the card with [`super::open_card`]; [`super::fold_ledger`] keeps its summary
/// current and takes it down once the ask leaves the open set.
pub struct AskCardState {
    pub request_id: String,
    pub context_id: ContextId,
    pub detail: AskDetail,
    /// A reassignment (`e` or `t`) is in flight and has not landed.
    pub reassigning: bool,
}

/// Ask card arming state kept beside the card; `armed` reflects the last frame
/// drawn so keys act on the card only after its hints have been shown.
pub struct CardArming {
    pub request_id: String,
    clock: kaijutsu_client::AskArming<std::time::Instant>,
    armed: bool,
}

impl CardArming {
    /// A card for `request_id` first drawn at `now`, disarmed.
    pub fn shown(request_id: String, now: std::time::Instant) -> Self {
        Self { request_id, clock: kaijutsu_client::AskArming::shown(now), armed: false }
    }

    /// Whether the last frame drew the card armed.
    pub fn armed(&self) -> bool {
        self.armed
    }

    /// Arm if the hold has passed at `now`. True when that changed.
    pub fn tick(&mut self, now: std::time::Instant) -> bool {
        if !self.armed && self.clock.armed(now) {
            self.armed = true;
            return true;
        }
        false
    }

    /// A key that went past the disarmed card at `now`.
    pub fn keystroke(&mut self, now: std::time::Instant) {
        self.clock.keystroke(now);
    }
}

/// The ledger view's live state (`Ctrl+A l`): every row, full records keyed by
/// request id for the bottom master/detail pane, the cursor, detail scroll,
/// and whether `/` has put it into filter-typing mode.
#[derive(Default)]
pub struct LedgerViewState {
    pub rows: Vec<LedgerRow>,
    pub details: HashMap<String, AskDetail>,
    pub filter: String,
    pub selected: usize,
    pub detail_scroll: usize,
    pub filtering: bool,
    /// The selected ask opened full-screen after `Enter`; `Esc` returns to the split list.
    pub detail: Option<AskDetail>,
}

impl LedgerViewState {
    /// How many rows the current filter admits — [`Self::selected`]'s valid
    /// range.
    pub fn visible_len(&self) -> usize {
        filtered_rows(&self.rows, &self.filter).len()
    }

    /// The request id `j`/`k`'s cursor is on, or `None` when the filter
    /// admits nothing.
    pub fn selected_request_id(&self) -> Option<String> {
        filtered_rows(&self.rows, &self.filter)
            .get(self.selected)
            .map(|r| r.request_id().to_string())
    }

    /// Full record for the currently selected row, when loaded.
    pub fn selected_detail(&self) -> Option<&AskDetail> {
        let id = self.selected_request_id()?;
        self.details.get(&id)
    }

    pub fn move_down(&mut self) {
        let len = self.visible_len();
        if len > 0 {
            let next = (self.selected + 1).min(len - 1);
            if next != self.selected {
                self.selected = next;
                self.detail_scroll = 0;
            }
        }
    }

    pub fn move_up(&mut self) {
        let next = self.selected.saturating_sub(1);
        if next != self.selected {
            self.selected = next;
            self.detail_scroll = 0;
        }
    }
}

/// Kernel work about asks that a key asked for ([`crate::app::App::ask_work`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskWork {
    /// Read the ledger view's rows: the open asks named here, then the
    /// recent answers.
    OpenLedger { open: Vec<String> },
    /// Read one ask in full for the ledger view (`Enter`).
    Show(String),
    /// Answer one ask.
    Decide { request_id: String, verdict: AskVerdict, remember: Option<Remember> },
    /// Reassign one ask: `to: None` goes to the next reviewer above, and
    /// naming yourself takes it over.
    Escalate { request_id: String, to: Option<PrincipalId> },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asks::fixtures::{self, pending};

    /// Each viewer's card shows exactly the keys they have, in the words
    /// the design gives them.
    #[test]
    fn a_drift_ask_offers_no_standing_rule() {
        let me = PrincipalId::new();
        let mut summary = fixtures::summary("drift-1", ContextId::new(), "push drift from lane");
        summary.origin = kaijutsu_types::AskOrigin::Drift;
        summary.statements.clear();
        summary.reviewer = Some(kaijutsu_types::PrincipalRef { id: me, name: "ann".into() });
        summary.performer = Some(kaijutsu_types::PrincipalRef { id: PrincipalId::new(), name: "coder".into() });
        let offer = Offer::of(&summary, Some(me));
        assert!(offer.review && !offer.always && !offer.remember, "{offer:?}");
        assert!(offer.refusal(AskDecision::AllowAlways, "drift-1").is_some());
        assert!(offer.refusal(AskDecision::AllowOnce, "drift-1").is_none());
        assert!(offer.refusal(AskDecision::Deny, "drift-1").is_none());
    }

    #[test]
    fn a_filter_narrows_both_sections() {
        let rows = vec![pending("p1", "kaijutsu"), pending("p2", "scorer")];
        let visible = filtered_rows(&rows, "scorer");
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].request_id(), "p2");
    }

    #[test]
    fn an_empty_filter_admits_everything() {
        let rows = vec![pending("p1", "kaijutsu"), pending("p2", "scorer")];
        assert_eq!(filtered_rows(&rows, "").len(), 2);
    }
}
