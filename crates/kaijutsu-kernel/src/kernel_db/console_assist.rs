//! Console assist: the private performer, the assist context it performs, and
//! the one-shot proposals the assist model leaves for its owner.
//!
//! The assist model can only propose. Each proposal is a ledger ask of origin
//! `ConsoleAssist` with no statements and no source, plus a row in
//! `approval_console_proposals` holding the exact canonical payload the owner
//! decides on. Only [`KernelDb::decide_console_proposal`] decides one: it
//! checks the decider, the epoch, the stop flag and the payload digest in the
//! same write transaction that moves the ask, so a stop, a new epoch or a
//! restart cannot interleave with an allow. `kj ledger` and the `decideAsk` RPC
//! refuse the origin.

use rusqlite::{Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};

use super::llm_characters::INTERNAL_ACTOR_PREFIX;
use super::*;

/// A person's assist context and the epoch it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleAssistRow {
    pub assist_ctx: ContextId,
    pub owner: PrincipalId,
    pub console_ctx: ContextId,
    pub actor: PrincipalId,
    /// Starts at 1; a new assist run bumps it, which abandons every pending
    /// proposal of the earlier epoch.
    pub epoch: i64,
    /// Set while the assist is stopped; a new epoch clears it.
    pub stopped_at: Option<i64>,
}

/// What a stop changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedAssist {
    /// The epoch the stop ended.
    pub epoch: i64,
    /// Ask ids of the proposals the stop abandoned; a proposal already
    /// decided is not among them.
    pub abandoned: Vec<String>,
}

/// Where a proposal's operation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalRunState {
    /// Not started: undecided, denied or abandoned (the ask's status says which).
    Waiting,
    /// Allowed; the operation is running.
    Running,
    Done,
    Failed,
    /// The run started and its outcome was not recorded.
    Unknown,
}

impl ProposalRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "waiting" => Self::Waiting,
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }
}

/// How a run that started ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalOutcome {
    Done,
    Failed,
}

/// A stored proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleProposal {
    pub request_id: String,
    pub assist_ctx: ContextId,
    pub epoch: i64,
    pub op: String,
    /// Canonical JSON, the bytes `digest` covers.
    pub payload: String,
    pub digest: String,
    pub run_state: ProposalRunState,
    pub result: Option<String>,
}

/// What an owner's decision did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleDecided {
    pub request_id: String,
    pub allowed: bool,
    pub op: String,
    /// The stored payload to run, present only on an allow.
    pub payload: Option<String>,
}

/// Why a decision changed nothing. Each refusal except `NotAProposal` and
/// `AlreadyDecided` is also recorded in `approval_refusals`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleRefusal {
    NotAProposal,
    NotOwner,
    AlreadyDecided(String),
    Stopped,
    StaleEpoch { proposal: i64, current: i64 },
    DigestMismatch,
}

impl std::fmt::Display for ConsoleRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAProposal => f.write_str("the ask is not a console proposal"),
            Self::NotOwner => f.write_str("a console proposal is decided only by its owner in the console"),
            Self::AlreadyDecided(status) => write!(f, "the proposal was already decided ({status}); nothing ran"),
            Self::Stopped => f.write_str("the assist is stopped; nothing ran"),
            Self::StaleEpoch { proposal, current } => write!(
                f,
                "the proposal belongs to assist epoch {proposal} and the assist is on epoch {current}; nothing ran"
            ),
            Self::DigestMismatch => f.write_str("the stored proposal does not match its digest; nothing ran"),
        }
    }
}

/// A refusal, or a fault in the database.
#[derive(Debug, thiserror::Error)]
pub enum ConsoleDecideError {
    #[error("{0}")]
    Refused(ConsoleRefusal),
    #[error(transparent)]
    Db(#[from] KernelDbError),
}

impl From<rusqlite::Error> for ConsoleDecideError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.into())
    }
}

impl From<approval_ledger::error::LedgerError> for ConsoleDecideError {
    fn from(e: approval_ledger::error::LedgerError) -> Self {
        Self::Db(e.into())
    }
}

/// Sort object keys at every depth so equal values serialize to equal bytes.
fn canonicalize(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: std::collections::BTreeMap<_, _> =
                map.iter().map(|(k, v)| (k.clone(), canonicalize(v))).collect();
            serde_json::Value::Object(sorted.into_iter().collect())
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

/// The bytes a proposal is decided on.
pub fn canonical_payload(value: &serde_json::Value) -> String {
    // serde_json is built with `preserve_order` here, so key order is insertion
    // order; `canonicalize` inserts in sorted order at every depth.
    canonicalize(value).to_string()
}

/// sha256 of the payload text, lowercase hex.
pub fn payload_digest(payload: &str) -> String {
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

fn read_assist_row(row: &rusqlite::Row<'_>) -> SqliteResult<ConsoleAssistRow> {
    Ok(ConsoleAssistRow {
        assist_ctx: read_context_id(row, 0)?,
        owner: read_principal_id(row, 1)?,
        console_ctx: read_context_id(row, 2)?,
        actor: read_principal_id(row, 3)?,
        epoch: row.get(4)?,
        stopped_at: row.get(5)?,
    })
}

const ASSIST_COLUMNS: &str = "assist_ctx, owner_id, console_ctx, actor_id, epoch, stopped_at";

fn read_proposal(row: &rusqlite::Row<'_>) -> SqliteResult<ConsoleProposal> {
    let state: String = row.get(6)?;
    Ok(ConsoleProposal {
        request_id: row.get(0)?,
        assist_ctx: read_context_id(row, 1)?,
        epoch: row.get(2)?,
        op: row.get(3)?,
        payload: row.get(4)?,
        digest: row.get(5)?,
        run_state: ProposalRunState::parse(&state).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, format!("unknown run_state {state}").into())
        })?,
        result: row.get(7)?,
    })
}

const PROPOSAL_COLUMNS: &str = "request_id, assist_ctx, epoch, op, payload, digest, run_state, result";

impl KernelDb {
    /// Run `f` in one IMMEDIATE transaction: the write lock is taken first, so
    /// every check `f` makes holds when its writes commit. An `Err` rolls back.
    pub(super) fn in_immediate_transaction<T>(&self, f: impl FnOnce(&Self) -> KernelDbResult<T>) -> KernelDbResult<T> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let out = f(self)?;
        tx.commit()?;
        Ok(out)
    }

    /// The internal actor that performs `owner`'s assist context, made once.
    /// Its character row has no rc directory, is not a root and carries the
    /// reserved name `assist.<owner short id>`; name-level readers do not
    /// return it.
    pub fn ensure_internal_actor(&self, owner: PrincipalId) -> KernelDbResult<PrincipalId> {
        self.in_immediate_transaction(|db| {
            let existing: Option<Vec<u8>> = db.conn.query_row(
                "SELECT principal_id FROM internal_actors WHERE owner_id = ?1",
                params![blob_param(owner.as_bytes())],
                |row| row.get(0),
            ).optional()?;
            if let Some(bytes) = existing {
                return PrincipalId::try_from_slice(&bytes)
                    .ok_or_else(|| KernelDbError::Corrupt("internal actor with a malformed principal id".into()));
            }
            let actor = PrincipalId::new();
            db.insert_character_row(&CharacterRow {
                principal_id: actor,
                name: format!("{INTERNAL_ACTOR_PREFIX}{}", owner.short()),
                created_at: now_millis(),
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                root: false,
                rc_dir: None,
                console_ctx: None,
                mcp_hub_ctx: None,
            })?;
            db.conn.execute(
                "INSERT INTO internal_actors (principal_id, owner_id, kind) VALUES (?1, ?2, 'console_assist')",
                params![blob_param(actor.as_bytes()), blob_param(owner.as_bytes())],
            )?;
            Ok(actor)
        })
    }

    pub fn is_internal_actor(&self, principal: PrincipalId) -> KernelDbResult<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM internal_actors WHERE principal_id = ?1)",
            params![blob_param(principal.as_bytes())],
            |row| row.get(0),
        )?)
    }

    /// The person an internal actor works for, or `None` for any other principal.
    pub fn internal_actor_owner(&self, principal: PrincipalId) -> KernelDbResult<Option<PrincipalId>> {
        Ok(self.conn.query_row(
            "SELECT owner_id FROM internal_actors WHERE principal_id = ?1",
            params![blob_param(principal.as_bytes())],
            |row| read_principal_id(row, 0),
        ).optional()?)
    }

    /// Whether an internal actor performs `ctx`. A context it performs is an
    /// assist context or a copy of one (a fork, a rotation).
    pub fn context_performed_by_internal_actor(&self, ctx: ContextId) -> KernelDbResult<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM contexts c JOIN internal_actors i ON i.principal_id = c.performer
                           WHERE c.context_id = ?1)",
            params![blob_param(ctx.as_bytes())],
            |row| row.get(0),
        )?)
    }

    /// The person whose private context `ctx` is: the owner of an assist
    /// context, or of the internal actor that performs `ctx` (a fork or
    /// rotation of an assist). `None` for every other context. Read from the
    /// tables on each call, so a context made private a moment ago is never
    /// served from an earlier answer.
    pub fn console_private_owner(&self, ctx: ContextId) -> KernelDbResult<Option<PrincipalId>> {
        Ok(self.conn.query_row(
            "SELECT owner_id FROM console_assists WHERE assist_ctx = ?1
             UNION ALL
             SELECT i.owner_id FROM contexts c JOIN internal_actors i ON i.principal_id = c.performer
              WHERE c.context_id = ?1
             LIMIT 1",
            params![blob_param(ctx.as_bytes())],
            |row| read_principal_id(row, 0),
        ).optional()?)
    }

    /// Every private context with its owner: the same set
    /// [`Self::console_private_owner`] answers for, in one read.
    pub fn console_private_contexts(&self) -> KernelDbResult<Vec<(ContextId, PrincipalId)>> {
        let mut stmt = self.conn.prepare(
            "SELECT assist_ctx, owner_id FROM console_assists
             UNION
             SELECT c.context_id, i.owner_id FROM contexts c
               JOIN internal_actors i ON i.principal_id = c.performer",
        )?;
        let rows = stmt.query_map([], |row| Ok((read_context_id(row, 0)?, read_principal_id(row, 1)?)))?;
        Ok(rows.collect::<SqliteResult<_>>()?)
    }

    /// Replace the case-sensitive label prefixes that mark a context as isolated.
    pub fn set_isolated_label_prefixes(&mut self, prefixes: Vec<String>) {
        self.isolated_label_prefixes = prefixes;
    }

    /// Whether `label` matches any configured isolated context prefix
    /// (case-sensitive, default `isolated-`).
    pub fn is_isolated_label(&self, label: &str) -> bool {
        self.isolated_label_prefixes.iter().any(|prefix| !prefix.is_empty() && label.starts_with(prefix))
    }

    /// Mark `ctx` as an isolated context owned by `owner` (`isolated-*` prefix
    /// or `kj context create --isolated`).
    pub fn set_context_isolated(&self, ctx: ContextId, owner: PrincipalId) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO isolated_contexts (context_id, owner_id) VALUES (?1, ?2)",
            params![blob_param(ctx.as_bytes()), blob_param(owner.as_bytes())],
        )?;
        Ok(())
    }

    /// Owner of `ctx` if it is isolated (explicit row in `isolated_contexts`
    /// or label beginning with a configured isolated prefix, case-sensitive).
    pub fn isolated_context_owner(&self, ctx: ContextId) -> KernelDbResult<Option<PrincipalId>> {
        if let Some(owner) = self.conn.query_row(
            "SELECT owner_id FROM isolated_contexts WHERE context_id = ?1",
            params![blob_param(ctx.as_bytes())],
            |row| read_principal_id(row, 0),
        ).optional()? {
            return Ok(Some(owner));
        }
        let meta: Option<(Option<String>, PrincipalId)> = self.conn.query_row(
            "SELECT label, created_by FROM contexts WHERE context_id = ?1",
            params![blob_param(ctx.as_bytes())],
            |row| Ok((row.get(0)?, read_principal_id(row, 1)?)),
        ).optional()?;
        if let Some((Some(label), created_by)) = meta
            && self.is_isolated_label(&label)
        {
            let owner = self.live_lineage_root(ctx)?.unwrap_or(created_by);
            return Ok(Some(owner));
        }
        Ok(None)
    }

    /// Every isolated context with its owner (explicit row or case-sensitive
    /// isolated label prefix).
    pub fn isolated_contexts(&self) -> KernelDbResult<Vec<(ContextId, PrincipalId)>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        {
            let mut stmt = self.conn.prepare("SELECT context_id, owner_id FROM isolated_contexts")?;
            let rows = stmt.query_map([], |row| Ok((read_context_id(row, 0)?, read_principal_id(row, 1)?)))?;
            for row in rows {
                let (ctx, owner) = row?;
                seen.insert(ctx);
                out.push((ctx, owner));
            }
        }
        if !self.isolated_label_prefixes.iter().any(|p| !p.is_empty()) {
            return Ok(out);
        }
        let prefixed: Vec<(ContextId, PrincipalId, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT context_id, created_by, label FROM contexts WHERE label IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |row| Ok((read_context_id(row, 0)?, read_principal_id(row, 1)?, row.get(2)?)))?;
            rows.collect::<SqliteResult<_>>()?
        };
        for (ctx, created_by, label) in prefixed {
            if self.is_isolated_label(&label) && seen.insert(ctx) {
                let owner = self.live_lineage_root(ctx)?.unwrap_or(created_by);
                out.push((ctx, owner));
            }
        }
        Ok(out)
    }

    /// Record `owner`'s assist context at epoch 1. `actor` must be the owner's
    /// internal actor.
    pub fn register_console_assist(
        &self, assist_ctx: ContextId, owner: PrincipalId, console_ctx: ContextId, actor: PrincipalId,
    ) -> KernelDbResult<()> {
        self.in_immediate_transaction(|db| {
            if db.internal_actor_owner(actor)? != Some(owner) {
                return Err(KernelDbError::Validation(format!(
                    "principal {} is not the internal actor of {}", actor.short(), owner.short()
                )));
            }
            db.conn.execute(
                "INSERT INTO console_assists (assist_ctx, owner_id, console_ctx, actor_id, epoch, stopped_at)
                 VALUES (?1, ?2, ?3, ?4, 1, NULL)",
                params![
                    blob_param(assist_ctx.as_bytes()), blob_param(owner.as_bytes()),
                    blob_param(console_ctx.as_bytes()), blob_param(actor.as_bytes()),
                ],
            ).map_err(|e| map_unique_violation(e, format!("{} already has an assist context", owner.short())))?;
            Ok(())
        })
    }

    pub fn console_assist_for_owner(&self, owner: PrincipalId) -> KernelDbResult<Option<ConsoleAssistRow>> {
        Ok(self.conn.query_row(
            &format!("SELECT {ASSIST_COLUMNS} FROM console_assists WHERE owner_id = ?1"),
            params![blob_param(owner.as_bytes())],
            read_assist_row,
        ).optional()?)
    }

    pub fn console_assist_for_context(&self, ctx: ContextId) -> KernelDbResult<Option<ConsoleAssistRow>> {
        Ok(self.conn.query_row(
            &format!("SELECT {ASSIST_COLUMNS} FROM console_assists WHERE assist_ctx = ?1"),
            params![blob_param(ctx.as_bytes())],
            read_assist_row,
        ).optional()?)
    }

    /// Abandon every unsettled console proposal of `assist_ctx` and return
    /// their ask ids. Joins the caller's transaction.
    fn abandon_console_proposals(&self, assist_ctx: ContextId, reason: &str) -> KernelDbResult<Vec<String>> {
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT p.request_id FROM approval_console_proposals p
                 JOIN approvals a ON a.request_id = p.request_id
                 WHERE p.assist_ctx = ?1 AND a.status IN ('pending', 'claimed')",
            )?;
            stmt.query_map(params![blob_param(assist_ctx.as_bytes())], |row| row.get(0))?
                .collect::<SqliteResult<_>>()?
        };
        let mut abandoned = Vec::new();
        for id in ids {
            match approval_ledger::decide::abandon(&self.conn, &id, Some(reason)) {
                Ok(_) => abandoned.push(id),
                Err(approval_ledger::error::LedgerError::AlreadyDecided { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(abandoned)
    }

    /// Start a new assist epoch: clear the stop, and abandon every unsettled
    /// proposal of the earlier epoch, in one transaction. Returns the epoch.
    pub fn bump_assist_epoch(&self, assist_ctx: ContextId) -> KernelDbResult<i64> {
        self.in_immediate_transaction(|db| {
            let epoch: Option<i64> = db.conn.query_row(
                "UPDATE console_assists SET epoch = epoch + 1, stopped_at = NULL
                 WHERE assist_ctx = ?1 RETURNING epoch",
                params![blob_param(assist_ctx.as_bytes())],
                |row| row.get(0),
            ).optional()?;
            let epoch = epoch.ok_or_else(|| KernelDbError::NotFound(format!("assist context {}", assist_ctx.short())))?;
            db.abandon_console_proposals(assist_ctx, "a new assist epoch began; nothing ran")?;
            Ok(epoch)
        })
    }

    /// Stop the assist: no decision lands afterward, and every unsettled
    /// proposal is abandoned, in one write transaction. Stopping twice keeps
    /// the first stop time.
    pub fn stop_console_assist(&self, assist_ctx: ContextId) -> KernelDbResult<StoppedAssist> {
        self.in_immediate_transaction(|db| {
            let n = db.conn.execute(
                "UPDATE console_assists SET stopped_at = COALESCE(stopped_at, ?2) WHERE assist_ctx = ?1",
                params![blob_param(assist_ctx.as_bytes()), now_millis()],
            )?;
            if n == 0 {
                return Err(KernelDbError::NotFound(format!("assist context {}", assist_ctx.short())));
            }
            let abandoned = db.abandon_console_proposals(assist_ctx, "the assist was stopped; nothing ran")?;
            let epoch = db.conn.query_row(
                "SELECT epoch FROM console_assists WHERE assist_ctx = ?1",
                params![blob_param(assist_ctx.as_bytes())],
                |row| row.get(0),
            )?;
            Ok(StoppedAssist { epoch, abandoned })
        })
    }

    /// Record one proposal as a ledger ask for the assist's owner, with its
    /// side row, in one transaction. The ask has no statements, no source and
    /// no label; the actor is the internal actor and the reviewer the owner.
    /// Refuses when the assist is stopped.
    pub fn create_console_proposal(
        &self, assist_ctx: ContextId, op: &str, payload: &serde_json::Value, description: &str,
    ) -> KernelDbResult<String> {
        use approval_ledger::types::{NewAsk, NewOption, Origin};
        let assist = self.console_assist_for_context(assist_ctx)?
            .ok_or_else(|| KernelDbError::NotFound(format!("assist context {}", assist_ctx.short())))?;
        if assist.stopped_at.is_some() {
            return Err(KernelDbError::Validation("the assist is stopped; nothing was proposed".into()));
        }
        let payload = canonical_payload(payload);
        let digest = payload_digest(&payload);
        let ask = NewAsk {
            context_id: assist_ctx.as_bytes().to_vec(),
            actor_id: assist.actor.as_bytes().to_vec(),
            reviewer_id: assist.owner.as_bytes().to_vec(),
            principal_id: assist.actor.as_bytes().to_vec(),
            origin: Origin::ConsoleAssist,
            instance: Some("builtin.console".into()),
            tool: Some(op.to_string()),
            hook_id: None,
            description: description.to_string(),
            statements: vec![],
            authorized_label: None,
            rc_run_id: None,
            expires_at: None,
            options: vec![
                NewOption { option_id: "allow_once".into(), label: "Allow".into(), kind: "allow_once".into() },
                NewOption { option_id: "deny".into(), label: "Deny".into(), kind: "deny".into() },
            ],
            signals: vec![],
            cwd: None,
            exec_source: None,
            exec_stdin: None,
            continuation_epoch: Some(assist.epoch),
            env: vec![],
        };
        self.create_approval_ask_recorded(&ask, false, |conn, request| {
            // Re-read under the ask's transaction: a stop or new epoch that
            // landed since the read above must not leave a proposal behind.
            let (epoch, stopped): (i64, Option<i64>) = conn.query_row(
                "SELECT epoch, stopped_at FROM console_assists WHERE assist_ctx = ?1",
                params![blob_param(assist_ctx.as_bytes())],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if stopped.is_some() || epoch != assist.epoch {
                return Err(KernelDbError::Validation(
                    "the assist stopped or began a new epoch; nothing was proposed".into(),
                ));
            }
            conn.execute(
                "INSERT INTO approval_console_proposals (request_id, assist_ctx, epoch, op, payload, digest, run_state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting')",
                params![request, blob_param(assist_ctx.as_bytes()), epoch, op, payload, digest],
            )?;
            Ok(())
        })
    }

    /// The proposals `assist_ctx` made under `epoch`, whatever became of them.
    /// One submit opens one epoch and runs one turn, so this is also the
    /// turn's proposals.
    pub fn console_proposals_for_epoch(&self, assist_ctx: ContextId, epoch: i64) -> KernelDbResult<Vec<ConsoleProposal>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {PROPOSAL_COLUMNS} FROM approval_console_proposals WHERE assist_ctx = ?1 AND epoch = ?2"
        ))?;
        let rows = stmt.query_map(params![blob_param(assist_ctx.as_bytes()), epoch], read_proposal)?;
        Ok(rows.collect::<SqliteResult<_>>()?)
    }

    pub fn console_proposal(&self, request_id: &str) -> KernelDbResult<Option<ConsoleProposal>> {
        Ok(self.conn.query_row(
            &format!("SELECT {PROPOSAL_COLUMNS} FROM approval_console_proposals WHERE request_id = ?1"),
            params![request_id],
            read_proposal,
        ).optional()?)
    }

    /// Decide a proposal as `decider`. One IMMEDIATE transaction checks that
    /// the decider is the owner, the ask is open, the assist is not stopped and
    /// still on the proposal's epoch, and that the stored payload still matches
    /// its digest; then it decides through the ledger, redeems the answer (the
    /// approval worker never delivers this origin) and, on an allow, marks the
    /// proposal `running`. A deny leaves `run_state` at `waiting`. The caller
    /// runs the returned payload once, then calls
    /// [`Self::finish_console_proposal`].
    ///
    /// A refusal other than `NotAProposal` and `AlreadyDecided` is recorded in
    /// `approval_refusals` and leaves the ask open.
    pub fn decide_console_proposal(
        &self, request_id: &str, decider: PrincipalId, allow: bool,
    ) -> Result<ConsoleDecided, ConsoleDecideError> {
        let outcome = self.in_immediate_transaction(|db| db.decide_console_proposal_inner(request_id, decider, allow))?;
        outcome.map_err(ConsoleDecideError::Refused)
    }

    fn decide_console_proposal_inner(
        &self, request_id: &str, decider: PrincipalId, allow: bool,
    ) -> KernelDbResult<Result<ConsoleDecided, ConsoleRefusal>> {
        use approval_ledger::types::{ApprovalStatus, Origin};
        let conn = &self.conn;
        let Some(ask) = approval_ledger::ask::get_approval(conn, request_id)? else {
            return Ok(Err(ConsoleRefusal::NotAProposal));
        };
        let proposal = self.console_proposal(request_id)?;
        let (true, Some(proposal)) = (ask.origin == Origin::ConsoleAssist, proposal) else {
            return Ok(Err(ConsoleRefusal::NotAProposal));
        };
        let refuse = |reason: &str, refusal: ConsoleRefusal| -> KernelDbResult<Result<ConsoleDecided, ConsoleRefusal>> {
            approval_ledger::decide::record_refusal(conn, request_id, reason, Some(decider.as_bytes()), None)?;
            Ok(Err(refusal))
        };
        let assist = self.console_assist_for_context(proposal.assist_ctx)?.ok_or_else(|| {
            KernelDbError::Corrupt(format!("proposal {request_id} names an assist context with no assist row"))
        })?;
        if decider != assist.owner || ask.reviewer_id.as_deref() != Some(assist.owner.as_bytes().as_slice()) {
            return refuse("console_not_owner", ConsoleRefusal::NotOwner);
        }
        if !matches!(ask.status, ApprovalStatus::Pending | ApprovalStatus::Claimed) {
            // The ledger records the late answer in its event log and then
            // reports `AlreadyDecided`, which is the expected result here.
            // Any other error is a database fault and propagates.
            match approval_ledger::decide::decide(conn, request_id, approval_ledger::decide::DecideInput {
                allow,
                decided_by: Some(approval_ledger::decide::Answerer { principal: decider.as_bytes(), context: None }),
                ..Default::default()
            }) {
                Err(approval_ledger::error::LedgerError::AlreadyDecided { .. }) => {}
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(KernelDbError::Corrupt(format!(
                    "ask {request_id} was {} yet accepted a late decision", ask.status
                ))),
            }
            return Ok(Err(ConsoleRefusal::AlreadyDecided(ask.status.to_string())));
        }
        if assist.stopped_at.is_some() {
            return refuse("console_stopped", ConsoleRefusal::Stopped);
        }
        if proposal.epoch != assist.epoch {
            return refuse(
                "console_stale_epoch",
                ConsoleRefusal::StaleEpoch { proposal: proposal.epoch, current: assist.epoch },
            );
        }
        if payload_digest(&proposal.payload) != proposal.digest {
            return refuse("console_digest_mismatch", ConsoleRefusal::DigestMismatch);
        }
        approval_ledger::decide::decide(conn, request_id, approval_ledger::decide::DecideInput {
            allow,
            decided_by: Some(approval_ledger::decide::Answerer { principal: decider.as_bytes(), context: None }),
            decided_option: Some(if allow { "allow_once" } else { "deny" }),
            ..Default::default()
        })?;
        approval_ledger::decide::redeem_ask(conn, request_id)?;
        if allow {
            conn.execute(
                "UPDATE approval_console_proposals SET run_state = 'running' WHERE request_id = ?1",
                params![request_id],
            )?;
        }
        Ok(Ok(ConsoleDecided {
            request_id: request_id.to_string(),
            allowed: allow,
            op: proposal.op,
            payload: allow.then_some(proposal.payload),
        }))
    }

    /// Record how an allowed proposal's run ended. Refuses unless it is `running`.
    pub fn finish_console_proposal(
        &self, request_id: &str, outcome: ProposalOutcome, result: Option<&str>,
    ) -> KernelDbResult<()> {
        let state = match outcome {
            ProposalOutcome::Done => ProposalRunState::Done,
            ProposalOutcome::Failed => ProposalRunState::Failed,
        };
        let n = self.conn.execute(
            "UPDATE approval_console_proposals SET run_state = ?2, result = ?3
             WHERE request_id = ?1 AND run_state = 'running'",
            params![request_id, state.as_str(), result],
        )?;
        if n == 0 {
            return Err(KernelDbError::Validation(format!(
                "proposal {request_id} is not running; its outcome was not recorded"
            )));
        }
        Ok(())
    }

    /// Cold-start settlement of console assists: a run that was `running` when
    /// the process ended becomes `unknown`, and every assist is stopped, so no
    /// allow survives a restart. Joins the caller's transaction.
    pub(super) fn settle_console_assists_on_restart(&self) -> KernelDbResult<()> {
        self.conn.execute(
            "UPDATE approval_console_proposals SET run_state = 'unknown' WHERE run_state = 'running'",
            [],
        )?;
        self.conn.execute(
            "UPDATE console_assists SET stopped_at = COALESCE(stopped_at, ?1)",
            params![now_millis()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
