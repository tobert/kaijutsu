//! Durable, SQLite-backed ledger for human-in-the-loop authorization of agent actions.
//!
//! Takes a borrowed `&Connection`; callers own connection lifecycle and call [`schema::migrate`]
//! once at startup. Storage and invariants only — policy belongs above this crate.
//!
//! Guarantees:
//! 1. **Durable before asked** — [`ask::create_ask`] commits before returning `request_id`.
//! 2. **Fail-closed** — [`types::ApprovalStatus::is_allowed`] is true only for `Allowed`.
//! 3. **No allow-always on free variables** — [`rules::learn_from_approval`] and a SQLite trigger
//!    reject ALLOW rules on statements with free variables (DENY rules are permitted).
//! 4. **Label-not-id scoping** — [`rules::redeem`] distinguishes missing rules from
//!    [`error::LedgerError::LabelMismatch`].
//! 5. **Single winner** — [`claim::claim`] / [`claim::claim_next`] use `BEGIN IMMEDIATE` + atomic `UPDATE`.
//! 6. **Immutable terminal state** — [`decide::decide`] records late answers as `late_decision`
//!    events and returns [`error::LedgerError::AlreadyDecided`].

pub mod ask;
pub mod changes;
pub mod claim;
pub mod council;
pub mod council_observation;
pub mod decide;
pub mod error;
mod events;
pub mod generation;
pub mod rc_runs;
pub mod rules;
pub mod schema;
mod time;
pub mod types;

pub use error::{LedgerError, Result};
pub use schema::migrate;

/// Shared test fixtures (in-memory migrated `Connection` and minimal builders).
#[cfg(test)]
pub(crate) mod fixtures {
    use rusqlite::Connection;

    use crate::decide::Answerer;
    use crate::types::{
        NewAsk, NewOption, NewPlanCommand, NewPlanStatement, NewPlanVar, NewPlannedValue, Origin,
        VarBinding,
    };

    /// The context `minimal_ask` raises its ask from.
    pub(crate) const ASKING_CONTEXT: &[u8] = &[1, 2, 3, 4];

    /// A second context used to prove context does not determine review.
    pub(crate) const PEER_CONTEXT: &[u8] = &[7, 7, 7, 7];

    /// An answerer acting as the assigned reviewer.
    pub(crate) fn reviewer(principal: &'static [u8]) -> Answerer<'static> {
        Answerer { principal, context: Some(PEER_CONTEXT) }
    }

    /// An answerer acting as the performer, in another context.
    pub(crate) fn actor(principal: &'static [u8]) -> Answerer<'static> {
        Answerer { principal, context: Some(PEER_CONTEXT) }
    }

    pub(crate) fn open_memory() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        crate::schema::migrate(&conn).expect("migrate");
        conn
    }

    /// Pre-`redeemed` schema where `approval_events.kind` still carries a value-enum `CHECK`.
    pub(crate) fn open_memory_with_legacy_kind_check() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(
            "CREATE TABLE approval_events (
                request_id     TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
                seq            INTEGER NOT NULL,
                kind           TEXT    NOT NULL
                    CHECK (kind IN ('claimed', 'decided', 'expired', 'abandoned', 'late_decision')),
                actor          BLOB,
                decided_option TEXT,
                remember_scope TEXT,
                auto_reason    TEXT,
                note           TEXT,
                created_at     INTEGER NOT NULL
                    DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
                PRIMARY KEY (request_id, seq)
            );",
        )
        .expect("legacy approval_events");
        crate::schema::migrate(&conn).expect("migrate");
        conn
    }

    pub(crate) fn minimal_ask() -> NewAsk {
        NewAsk {
            context_id: ASKING_CONTEXT.to_vec(),
            actor_id: b"coder".to_vec(),
            reviewer_id: b"amy".to_vec(),
            principal_id: vec![9, 9, 9],
            origin: Origin::ShellGate,
            instance: Some("builtin.shell".into()),
            tool: Some("shell".into()),
            hook_id: None,
            description: "rm -rf ${TARGET}".into(),
            statements: vec![],
            authorized_label: Some("rm target".into()),
            rc_run_id: None,
            expires_at: None,
            options: vec![
                NewOption { option_id: "allow_once".into(), label: "Allow once".into(), kind: "allow_once".into() },
                NewOption { option_id: "deny".into(), label: "Deny".into(), kind: "deny".into() },
            ],
            signals: vec![],
            cwd: None,
            exec_source: None,
            exec_stdin: None,
            continuation_epoch: None,
            env: vec![],
        }
    }

    /// One statement (`rm ${TARGET}`), digest-identified, with one variable tagged `binding`.
    pub(crate) fn statement_with_var(digest: &str, binding: VarBinding) -> NewPlanStatement {
        NewPlanStatement {
            statement_digest: digest.to_string(),
            rendered: "rm ${TARGET}".into(),
            statement_kind: "command".into(),
            commands: vec![NewPlanCommand {
                name: "rm".into(),
                args: vec![NewPlannedValue::Plain("${TARGET}".into())],
                redirects: vec![],
                backgrounded: false,
            }],
            vars: vec![NewPlanVar { name: "TARGET".into(), binding }],
        }
    }

    pub(crate) fn ask_with_statement(digest: &str, binding: VarBinding, label: &str) -> NewAsk {
        let mut ask = minimal_ask();
        ask.statements = vec![statement_with_var(digest, binding)];
        ask.authorized_label = Some(label.to_string());
        ask
    }
}
