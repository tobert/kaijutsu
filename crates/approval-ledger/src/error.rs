//! Error type for approval-ledger operations.

use thiserror::Error;

/// Errors from approval-ledger operations.
#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("approval request {0} not found")]
    NotFound(String),

    /// Request already reached a terminal status; late answers are still recorded as `late_decision` events.
    #[error("approval request {request_id} already reached terminal status `{status}`; re-deciding is refused")]
    AlreadyDecided { request_id: String, status: String },

    #[error("approval request {request_id} cannot be claimed: status is `{status}`, not `pending`")]
    NotClaimable { request_id: String, status: String },

    /// Answering actor performed the operation; refusal is logged to `approval_refusals`.
    #[error(
        "approval request {request_id} cannot be approved by its performing actor: {reason}"
    )]
    SelfApproval {
        request_id: String,
        reason: &'static str,
    },

    #[error("approval request {request_id} may only be answered by its assigned reviewer")]
    UnauthorizedReviewer { request_id: String },

    #[error("approval request {request_id} has no recorded actor or reviewer and cannot be answered")]
    UnresolvedIdentity { request_id: String },

    #[error("approval request {request_id} may only be cancelled by its performer or requester")]
    CancelUnauthorized { request_id: String },

    #[error("approval request {request_id} may only be escalated by its assigned reviewer or the lineage root of its context")]
    EscalateUnauthorized { request_id: String },

    #[error("approval request {request_id} cannot assign its performer as reviewer")]
    ReviewerIsActor { request_id: String },

    /// Allow-always rule refused because the statement has a free variable (deny rules are permitted).
    #[error(
        "refusing to create an allow-always rule from request {request_id}: statement {stmt_seq} \
         has a free variable `${var_name}` — a rule on this statement_digest would authorize \
         whatever that variable resolves to on a future run, not what the human was shown"
    )]
    FreeVariableRule {
        request_id: String,
        stmt_seq: i64,
        var_name: String,
    },

    #[error("cannot learn a rule from request {request_id}: no statement at position {stmt_seq}")]
    NoSuchStatement { request_id: String, stmt_seq: i64 },

    #[error("cannot learn a rule from request {0}: it has no recorded authorized_label")]
    NoLabelRecorded(String),

    /// Redemption presented a label that does not match the rule's `authorized_label`.
    #[error(
        "label mismatch redeeming a rule for statement_digest {statement_digest}: the rule authorizes \
         `{authorized_label}`, this redemption presented `{presented_label}` — refusing to widen scope"
    )]
    LabelMismatch {
        statement_digest: String,
        authorized_label: String,
        presented_label: String,
    },

    #[error("cannot learn a character rule from request {0}: it has no recorded performer")]
    NoActorRecorded(String),

    #[error("rule {0} not found")]
    RuleNotFound(String),
    #[error("rule {0} can be forgotten only by its creator")]
    NotRuleCreator(String),
    #[error("ask {0} has no command family to learn: a family rule needs a planned shell command")]
    NoFamilyKey(String),

    #[error("rc run {0} not found")]
    RunNotFound(String),

    #[error("rc run {0} was already finished")]
    RunAlreadyFinished(String),

    #[error("rc run {0} already has a recorded script_count")]
    RunScriptCountAlreadySet(String),

    #[error("rc run {0} has no recorded script_count")]
    RunScriptCountUnset(String),

    #[error("rc run {run_id} cannot begin another script: script_count is {script_count}")]
    RunScriptCountReached { run_id: String, script_count: i64 },

    #[error("rc run {0} has started settlement and cannot begin another script")]
    RunSettlementStarted(String),

    /// No script with this sequence exists in the named rc run.
    #[error("rc run {run_id} has no script at sequence {seq}")]
    RunScriptNotFound { run_id: String, seq: i64 },

    /// A retained script result is immutable once recorded.
    #[error("rc run {run_id} script {seq} already has a different retained result")]
    RunScriptResultConflict { run_id: String, seq: i64 },

    /// A script projection is immutable once recorded.
    #[error("rc run {run_id} script {seq} already has a different output block")]
    RunScriptProjectionConflict { run_id: String, seq: i64 },

    #[error("rc run {run_id} script {seq} has no retained result")]
    RunScriptResultNotRetained { run_id: String, seq: i64 },

    #[error("rc run {run_id} already intends outcome `{recorded}`, not `{requested}`")]
    RunIntendedOutcomeConflict { run_id: String, recorded: String, requested: String },

    /// A run cannot finish while a script that began lacks a retained result
    /// or output projection, or when an ok run did not begin every script.
    #[error("rc run {0} is not settled")]
    RunNotSettled(String),

    /// `redeem_ask` called on an ask with no answer (`pending`, `claimed`, `expired`, or uncancelled `abandoned`).
    #[error("approval request {request_id} carries no answer to redeem: status is `{status}`, not `allowed` or `denied`")]
    NotDecided { request_id: String, status: String },

    /// A council decision that breaks a rule the schema also enforces
    /// (a miss without a cause, a cause without a miss, a duplicate key).
    /// Refused before any row is written.
    #[error("invalid council decision: {0}")]
    InvalidCouncilDecision(String),

    /// A council observation or reviewer skip that breaks a rule the schema
    /// also enforces (a miss without a cause, an answer without a choice),
    /// or that names no council decision. Refused before any row is written.
    #[error("invalid council observation: {0}")]
    InvalidCouncilObservation(String),
}

pub type Result<T> = std::result::Result<T, LedgerError>;
