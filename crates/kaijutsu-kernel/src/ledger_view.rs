//! Typed reads of the approval ledger: the asks a client shows, one ask's
//! full record, and the asks that changed after a generation. The RPC
//! methods (`listAsks`, `getAsk`, the `LedgerEvents` push) and `kj ledger
//! list|show` all read through here, so the shell and the wire agree.
//!
//! Each read takes the `KernelDb` guard once, so a listing and the
//! generation it reports come from one consistent view.

use approval_ledger::types::{ApprovalRow, ApprovalStatus, Origin};
use kaijutsu_types::{
    AskDecision, AskDetail, AskEnv, AskFilter, AskOrigin, AskReassignment, AskStatus, AskSummary, AskView, ContextId,
    PrincipalId, PrincipalRef,
};

use crate::kernel_db::KernelDb;

/// Whether an ask on `context_id` must be withheld from `as_`.
/// Private console-assist contexts conceal `Refusal` asks; isolated contexts
/// conceal all asks for non-owners.
fn ask_withheld(
    db: &KernelDb,
    origin: AskOrigin,
    context_id: Option<ContextId>,
    as_: &crate::runtime::console_assist::ReadAs,
) -> bool {
    let isolated = match context_id {
        Some(context) => db.isolated_context_owner(context),
        None => Ok(None),
    };
    let isolated_withheld = match (isolated, as_) {
        (Ok(None), _) => false,
        (Ok(Some(owner)), crate::runtime::console_assist::ReadAs::OwnerUserKey(key)) => key.owner() != owner,
        _ => true,
    };
    if isolated_withheld {
        return true;
    }
    if origin != AskOrigin::Refusal {
        return false;
    }
    let private = match context_id {
        Some(context) => db.console_private_owner(context),
        None => Ok(None),
    };
    match (private, as_) {
        (Ok(None), _) => false,
        (Ok(Some(owner)), crate::runtime::console_assist::ReadAs::OwnerUserKey(key)) => key.owner() != owner,
        _ => true,
    }
}

/// Redact summary fields for a concealed private refusal ask or isolated ask.
pub fn conceal_asks(db: &KernelDb, asks: &mut [AskSummary], as_: &crate::runtime::console_assist::ReadAs) {
    for ask in asks.iter_mut() {
        if ask_withheld(db, ask.origin, ask.context_id, as_) {
            ask.context_id = None;
            ask.tool_call_block_id = None;
            ask.description = crate::runtime::console_assist::HELD_PLACEHOLDER.to_string();
            ask.statements.clear();
            ask.requester = None;
            ask.performer = None;
            ask.reviewer = None;
            ask.lineage_root = None;
        }
    }
}

/// Redact both summary and detail fields (`decided_by`, `reassignments`,
/// `label`, `exec_source`, `cwd`, `env`, and tool/hook targets) for a
/// concealed private refusal ask or isolated ask.
pub fn conceal_ask_detail(db: &KernelDb, detail: &mut AskDetail, as_: &crate::runtime::console_assist::ReadAs) {
    if ask_withheld(db, detail.summary.origin, detail.summary.context_id, as_) {
        conceal_asks(db, std::slice::from_mut(&mut detail.summary), as_);
        detail.summary.has_exec_source = false;
        detail.instance = None;
        detail.tool = None;
        detail.hook_id = None;
        detail.label = None;
        detail.exec_source = None;
        detail.cwd = None;
        detail.env.clear();
        if let Some(decision) = &mut detail.decision {
            decision.decided_by = None;
            decision.option = None;
            decision.remember_scope = None;
            decision.auto_reason = None;
        }
        detail.redeemed_at_ms = None;
        detail.publication_abandoned = None;
        detail.reassignments.clear();
    }
}

/// A ledger listing: the asks, the generation they were read at, and how
/// many matched before the limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskListing {
    pub generation: i64,
    pub asks: Vec<AskSummary>,
    pub total: u64,
}

/// Asks matching `filter`, oldest first in the queue and newest first in
/// history. A `status` decides the view by its own terminality.
pub fn list_asks(db: &KernelDb, filter: &AskFilter) -> Result<AskListing, String> {
    let (statuses, newest_first) = match filter.status {
        Some(status) => {
            let status = ledger_status(status);
            (vec![status], status.is_terminal())
        }
        None => match filter.view {
            AskView::Queue => (vec![ApprovalStatus::Pending], false),
            AskView::History => (
                vec![ApprovalStatus::Allowed, ApprovalStatus::Denied, ApprovalStatus::Expired, ApprovalStatus::Abandoned],
                true,
            ),
        },
    };
    let ledger_filter = approval_ledger::ask::AskListFilter {
        statuses,
        origin: filter.origin.map(ledger_origin),
        since_ms: filter.since_ms,
        limit: filter.limit.map_or(i64::MAX, i64::from),
        newest_first,
    };
    let conn = db.conn_for_ledger();
    let generation = approval_ledger::generation::current(conn).map_err(|e| e.to_string())?;
    let (rows, total) = approval_ledger::ask::list_asks_filtered(conn, &ledger_filter).map_err(|e| e.to_string())?;
    let asks = rows.iter().map(|row| summary(db, row)).collect::<Result<Vec<_>, _>>()?;
    // `list_asks_filtered` never returns a console assist ask, so every row converted.
    Ok(AskListing { generation, asks, total: u64::try_from(total).map_err(|_| format!("negative ask count {total}"))? })
}

/// One ask's full record, or `None` when no such ask exists.
pub fn get_ask(db: &KernelDb, request_id: &str) -> Result<Option<AskDetail>, String> {
    let conn = db.conn_for_ledger();
    let Some(row) = approval_ledger::ask::get_approval(conn, request_id).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if ask_origin(row.origin).is_none() {
        return Ok(None);
    }
    let env = approval_ledger::ask::load_ask_env(conn, request_id).map_err(|e| e.to_string())?
        .into_iter().map(|e| AskEnv { name: e.name, value: e.value }).collect();
    let redeemed_at_ms = approval_ledger::ask::redeemed_at(conn, request_id).map_err(|e| e.to_string())?;
    let publication_abandoned = db.approval_pair_abandoned_reason(request_id).map_err(|e| e.to_string())?;
    // A cancellation records who cancelled and `cancel`; an expiry or a
    // restart sweep records neither.
    let decision = if row.decided_by.is_some() || row.decided_option.is_some() || row.auto_reason.is_some() {
        Some(AskDecision {
            decided_by: row.decided_by.as_deref().map(|raw| principal_ref(db, raw)).transpose()?,
            option: row.decided_option.clone(),
            remember_scope: row.remember_scope.clone(),
            auto_reason: row.auto_reason.clone(),
        })
    } else {
        None
    };
    let mut reassignments = Vec::new();
    for event in approval_ledger::ask::list_events(conn, request_id).map_err(|e| e.to_string())? {
        if event.kind != approval_ledger::types::EventKind::Escalated {
            continue;
        }
        let (Some(to), Some(by)) = (event.to_reviewer.as_deref(), event.actor.as_deref()) else {
            // An escalation recorded before the reviewers were columns.
            continue;
        };
        reassignments.push(AskReassignment {
            from: event.from_reviewer.as_deref().map(|raw| principal_ref(db, raw)).transpose()?,
            to: principal_ref(db, to)?,
            by: principal_ref(db, by)?,
            at_ms: event.created_at,
        });
    }
    Ok(Some(AskDetail {
        summary: summary(db, &row)?,
        instance: row.instance,
        tool: row.tool,
        hook_id: row.hook_id,
        label: row.authorized_label,
        exec_source: row.exec_source,
        cwd: row.cwd,
        env,
        decision,
        redeemed_at_ms,
        publication_abandoned,
        reassignments,
    }))
}

/// Every ask whose latest change is newer than `generation`, each in its
/// current state, and the generation they bring a reader to. The returned
/// generation is at least `generation`, so a reader can always store it.
pub fn asks_changed_since(db: &KernelDb, generation: i64) -> Result<(i64, Vec<AskSummary>), String> {
    let conn = db.conn_for_ledger();
    let current = approval_ledger::generation::current(conn).map_err(|e| e.to_string())?;
    let changed = approval_ledger::changes::changed_since(conn, generation).map_err(|e| e.to_string())?;
    let asks = changed.iter()
        .filter(|(_, row)| ask_origin(row.origin).is_some())
        .map(|(_, row)| summary(db, row)).collect::<Result<Vec<_>, _>>()?;
    Ok((current.max(generation), asks))
}

/// The card for one ledger row. A row of an origin the feed does not carry
/// is an error, never another origin's card.
pub(crate) fn summary(db: &KernelDb, row: &ApprovalRow) -> Result<AskSummary, String> {
    let origin = ask_origin(row.origin)
        .ok_or_else(|| format!("ask {} is a {} ask, which the ask feed does not carry", row.request_id, row.origin))?;
    let statements = approval_ledger::ask::load_ask_statements(db.conn_for_ledger(), &row.request_id)
        .map_err(|e| e.to_string())?
        .into_iter().map(|s| s.statement.rendered).collect();
    // A lineage with no live root has none to name; the assigned reviewer
    // alone may reassign such an ask, as `kj ledger escalate` decides.
    let lineage_root = match ContextId::try_from_slice(&row.context_id)
        .map(|context| db.live_lineage_root(context))
        .transpose()
        .map_err(|e| format!("could not find the lineage root of ask '{}': {e}", row.request_id))?
        .flatten()
    {
        Some(root) => Some(principal_ref(db, root.as_bytes())?),
        None => None,
    };
    Ok(AskSummary {
        request_id: row.request_id.clone(),
        status: crate::kj::gate::ask_status(row.status),
        origin,
        context_id: ContextId::try_from_slice(&row.context_id),
        description: row.description.clone(),
        statements,
        requester: Some(principal_ref(db, &row.principal_id)?),
        performer: row.actor_id.as_deref().map(|raw| principal_ref(db, raw)).transpose()?,
        reviewer: row.reviewer_id.as_deref().map(|raw| principal_ref(db, raw)).transpose()?,
        created_at_ms: row.created_at,
        decided_at_ms: row.decided_at,
        tool_call_block_id: db.approval_tool_call(&row.request_id).map_err(|e| e.to_string())?,
        lineage_root,
        has_exec_source: row.exec_source.is_some(),
    })
}

/// A stored principal and its current name. A malformed id is a defect in
/// whatever wrote the row, so it fails the read.
fn principal_ref(db: &KernelDb, raw: &[u8]) -> Result<PrincipalRef, String> {
    let id = PrincipalId::try_from_slice(raw)
        .ok_or_else(|| format!("malformed {}-byte principal id in the ledger", raw.len()))?;
    let name = db.get_character(id)
        .map_err(|e| format!("could not resolve principal name: {e}"))?
        .map_or_else(|| id.short(), |character| character.name);
    Ok(PrincipalRef { id, name })
}

/// The wire origin of a ledger origin, or `None` for one the generic ask feed
/// does not carry. A console assist proposal is decided only through the
/// console entry, and the wire enum has no value for it, so no read here
/// converts one.
pub(crate) fn ask_origin(origin: Origin) -> Option<AskOrigin> {
    Some(match origin {
        Origin::Hook => AskOrigin::Hook,
        Origin::HookResult => AskOrigin::HookResult,
        Origin::ShellGate => AskOrigin::ShellGate,
        Origin::KjVerb => AskOrigin::KjVerb,
        Origin::Drift => AskOrigin::Drift,
        Origin::Refusal => AskOrigin::Refusal,
        Origin::Board => AskOrigin::Board,
        Origin::ConsoleAssist => return None,
    })
}

pub(crate) fn ledger_origin(origin: AskOrigin) -> Origin {
    match origin {
        AskOrigin::Hook => Origin::Hook,
        AskOrigin::HookResult => Origin::HookResult,
        AskOrigin::ShellGate => Origin::ShellGate,
        AskOrigin::KjVerb => Origin::KjVerb,
        AskOrigin::Drift => Origin::Drift,
        AskOrigin::Refusal => Origin::Refusal,
        AskOrigin::Board => Origin::Board,
    }
}

pub(crate) fn ledger_status(status: AskStatus) -> ApprovalStatus {
    match status {
        AskStatus::Pending => ApprovalStatus::Pending,
        AskStatus::Claimed => ApprovalStatus::Claimed,
        AskStatus::Allowed => ApprovalStatus::Allowed,
        AskStatus::Denied => ApprovalStatus::Denied,
        AskStatus::Expired => ApprovalStatus::Expired,
        AskStatus::Abandoned => ApprovalStatus::Abandoned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The origin and status maps are hand-written across a crate boundary,
    /// so a swapped pair would typecheck. Comparing rendered names catches it.
    #[test]
    fn origin_and_status_maps_agree_with_the_ledger_names() {
        for origin in [Origin::Hook, Origin::HookResult, Origin::ShellGate, Origin::KjVerb, Origin::Drift, Origin::Refusal, Origin::Board] {
            let wire = ask_origin(origin).expect("the feed carries this origin");
            assert_eq!(wire.as_str(), origin.as_str());
            assert_eq!(ledger_origin(wire), origin);
        }
        assert_eq!(ask_origin(Origin::ConsoleAssist), None);
        for status in [
            AskStatus::Pending, AskStatus::Claimed, AskStatus::Allowed,
            AskStatus::Denied, AskStatus::Expired, AskStatus::Abandoned,
        ] {
            assert_eq!(ledger_status(status).to_string(), status.as_str());
        }
    }

    /// The owner is the proposal's reviewer, the case where nothing but the
    /// origin keeps the ask out of the generic feed.
    #[test]
    fn a_console_proposal_never_reaches_the_generic_ask_reads() {
        use kaijutsu_types::{AskFilter, AskView};
        let db = KernelDb::temporary().unwrap();
        let (owner, console) = db.seed_test_root_console().unwrap();
        let assist = ContextId::new();
        let ws = db.get_or_create_default_workspace(owner).unwrap();
        let row = crate::kernel_db::ContextRow {
            context_id: assist, label: Some("assist".into()), system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live, created_at: 1, created_by: owner,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None, preset_id: None,
            concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None,
            origin_host: None, performer: None, supervisor_ctx: None, persona: None, board_id: None,
        };
        db.insert_context_with_document(&row, ws).unwrap();
        let actor = db.ensure_internal_actor(owner).unwrap();
        db.register_console_assist(assist, owner, console, actor).unwrap();
        let request = db.create_console_proposal(assist, "create_collaborator", &serde_json::json!({}), "make one").unwrap();
        let (before, _) = asks_changed_since(&db, 0).unwrap();
        assert!(before > 0, "the ask moved the ledger generation");

        let queue = list_asks(&db, &AskFilter::default()).unwrap();
        assert!((queue.asks.len(), queue.total) == (0, 0), "queue: {queue:?}");
        db.decide_console_proposal(&request, owner, true).unwrap();
        let history = list_asks(&db, &AskFilter { view: AskView::History, ..AskFilter::default() }).unwrap();
        assert!((history.asks.len(), history.total) == (0, 0), "history: {history:?}");
        for status in [AskStatus::Pending, AskStatus::Allowed] {
            let by_status = list_asks(&db, &AskFilter { status: Some(status), ..AskFilter::default() }).unwrap();
            assert_eq!(by_status.total, 0);
        }
        assert_eq!(get_ask(&db, &request).unwrap(), None);
        let (_, pushed) = asks_changed_since(&db, 0).unwrap();
        assert!(pushed.is_empty(), "feed: {pushed:?}");
        assert!(summary(&db, &db.get_approval(&request).unwrap().unwrap()).is_err(), "a card is never made of one");
    }

    #[test]
    fn conceal_ask_detail_redacts_private_refusal_metadata() {
        use crate::runtime::console_assist::{OwnerUserKey, ReadAs};
        let db = KernelDb::temporary().unwrap();
        let (owner, console) = db.seed_test_root_console().unwrap();
        let other = PrincipalId::new();
        let assist = ContextId::new();
        let ws = db.get_or_create_default_workspace(owner).unwrap();
        let row = crate::kernel_db::ContextRow {
            context_id: assist, label: Some("assist-priv".into()), system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live, created_at: 1, created_by: owner,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None, preset_id: None,
            concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None,
            origin_host: None, performer: None, supervisor_ctx: None, persona: None, board_id: None,
        };
        db.insert_context_with_document(&row, ws).unwrap();
        let actor = db.ensure_internal_actor(owner).unwrap();
        db.register_console_assist(assist, owner, console, actor).unwrap();

        let make_detail = || AskDetail {
            summary: AskSummary {
                request_id: "req-1".into(),
                status: AskStatus::Denied,
                origin: AskOrigin::Refusal,
                context_id: Some(assist),
                description: "secret refusal".into(),
                statements: vec!["stmt".into()],
                requester: Some(PrincipalRef { id: owner, name: "owner".into() }),
                performer: Some(PrincipalRef { id: actor, name: "internal".into() }),
                reviewer: Some(PrincipalRef { id: owner, name: "owner".into() }),
                created_at_ms: 1,
                decided_at_ms: Some(2),
                tool_call_block_id: None,
                lineage_root: Some(PrincipalRef { id: owner, name: "owner".into() }),
                has_exec_source: true,
            },
            instance: Some("inst".into()),
            tool: Some("tool".into()),
            hook_id: Some("hook".into()),
            label: Some("secret-label".into()),
            exec_source: Some("echo secret".into()),
            cwd: Some("/work/private".into()),
            env: vec![AskEnv { name: "TOKEN".into(), value: Some("shh".into()) }],
            decision: Some(AskDecision {
                decided_by: Some(PrincipalRef { id: owner, name: "owner".into() }),
                option: Some("deny".into()),
                remember_scope: Some("session".into()),
                auto_reason: Some("policy".into()),
            }),
            redeemed_at_ms: Some(9),
            publication_abandoned: Some("abandoned".into()),
            reassignments: vec![AskReassignment {
                from: Some(PrincipalRef { id: owner, name: "owner".into() }),
                to: PrincipalRef { id: other, name: "other".into() },
                by: Some(PrincipalRef { id: owner, name: "owner".into() }).unwrap(),
                at_ms: 3,
            }],
        };

        let mut hidden = make_detail();
        conceal_ask_detail(&db, &mut hidden, &ReadAs::Other);
        assert_eq!(hidden.summary.context_id, None);
        assert!(!hidden.summary.has_exec_source);
        assert_eq!(hidden.label, None);
        assert_eq!(hidden.exec_source, None);
        assert_eq!(hidden.cwd, None);
        assert!(hidden.env.is_empty());
        assert!(hidden.reassignments.is_empty());
        let decision = hidden.decision.as_ref().expect("decision retained without details");
        assert_eq!(decision.decided_by, None);
        assert_eq!(decision.option, None);
        assert_eq!(decision.remember_scope, None);
        assert_eq!(decision.auto_reason, None);
        assert_eq!(hidden.redeemed_at_ms, None);
        assert_eq!(hidden.publication_abandoned, None);
        assert_eq!(hidden.instance, None);
        assert_eq!(hidden.tool, None);
        assert_eq!(hidden.hook_id, None);

        let mut owned = make_detail();
        conceal_ask_detail(&db, &mut owned, &ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(owner)));
        assert_eq!(owned.label.as_deref(), Some("secret-label"));
        assert_eq!(owned.exec_source.as_deref(), Some("echo secret"));
        assert_eq!(owned.cwd.as_deref(), Some("/work/private"));
        assert_eq!(owned.env.len(), 1);
        assert_eq!(owned.reassignments.len(), 1);
        assert!(owned.decision.as_ref().and_then(|d| d.decided_by.as_ref()).is_some());
    }
}
