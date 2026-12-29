//! DDL for the approval ledger.
//!
//! `create_schema` is the single schema entry point (safe to call on every process start).
//! Statements are content-addressed in `approval_statements` keyed by `statement_digest`;
//! `approval_ask_statements` joins asks to their ordered statement lists (`(request_id, stmt_seq)`).
//! `approval_events` is an append-only ledger of every claim/decide/expire/abandon attempt
//! alongside the mutable `approvals` snapshot.

use rusqlite::{Connection, Result as SqliteResult};

/// Schema DDL applied in dependency order (`IF NOT EXISTS` throughout).
///
/// A change to an existing table needs its own step; `IF NOT EXISTS` skips it.
/// Value-enum `CHECK` constraints are omitted so Rust enums (`types.rs`) can grow without
/// rebuilding SQLite tables; fixed structural `CHECK`s (plain/redacted consistency, singleton
/// `ledger_generation`, council miss/threshold pairs) remain in SQL.
const DDL: &str = r#"
-- Content-addressed, unexpanded statements (one row per distinct digest).
CREATE TABLE IF NOT EXISTS approval_statements (
    statement_digest TEXT    NOT NULL PRIMARY KEY,
    rendered          TEXT    NOT NULL,
    statement_kind    TEXT    NOT NULL,
    -- Cached from approval_statement_vars: 1 iff any binding = 'free'.
    has_free_vars     INTEGER NOT NULL,
    created_at        INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);

CREATE TABLE IF NOT EXISTS approval_statement_commands (
    statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
    cmd_seq          INTEGER NOT NULL,
    name             TEXT    NOT NULL,
    backgrounded     INTEGER NOT NULL,
    PRIMARY KEY (statement_digest, cmd_seq)
);

-- Plain values carry value_text; redacted values withhold text and carry redact_kind + optional fingerprint.
CREATE TABLE IF NOT EXISTS approval_statement_args (
    statement_digest TEXT    NOT NULL,
    cmd_seq          INTEGER NOT NULL,
    arg_seq          INTEGER NOT NULL,
    value_kind       TEXT    NOT NULL,
    value_text       TEXT,
    redact_kind      TEXT,
    fingerprint      TEXT,
    PRIMARY KEY (statement_digest, cmd_seq, arg_seq),
    FOREIGN KEY (statement_digest, cmd_seq)
        REFERENCES approval_statement_commands(statement_digest, cmd_seq),
    CHECK (
        (value_kind = 'plain'    AND value_text IS NOT NULL AND redact_kind IS NULL)
        OR
        (value_kind = 'redacted' AND value_text IS NULL     AND redact_kind IS NOT NULL)
    )
);

-- Merge redirects (e.g. 2>&1) store a plain empty-string target.
CREATE TABLE IF NOT EXISTS approval_statement_redirects (
    statement_digest TEXT    NOT NULL,
    cmd_seq          INTEGER NOT NULL,
    redir_seq        INTEGER NOT NULL,
    op               TEXT    NOT NULL,
    value_kind       TEXT    NOT NULL,
    value_text       TEXT,
    redact_kind      TEXT,
    fingerprint      TEXT,
    PRIMARY KEY (statement_digest, cmd_seq, redir_seq),
    FOREIGN KEY (statement_digest, cmd_seq)
        REFERENCES approval_statement_commands(statement_digest, cmd_seq),
    CHECK (
        (value_kind = 'plain'    AND value_text IS NOT NULL AND redact_kind IS NULL)
        OR
        (value_kind = 'redacted' AND value_text IS NULL     AND redact_kind IS NOT NULL)
    )
);

CREATE TABLE IF NOT EXISTS approval_statement_vars (
    statement_digest TEXT NOT NULL,
    name             TEXT NOT NULL,
    binding          TEXT NOT NULL,
    PRIMARY KEY (statement_digest, name),
    FOREIGN KEY (statement_digest) REFERENCES approval_statements(statement_digest)
);

-- No FK on context_id so audit rows outlive archived/wiped contexts.
CREATE TABLE IF NOT EXISTS approvals (
    request_id       TEXT    NOT NULL PRIMARY KEY,
    context_id       BLOB    NOT NULL,
    actor_id         BLOB,
    reviewer_id      BLOB,
    principal_id     BLOB    NOT NULL,
    origin           TEXT    NOT NULL,
    instance         TEXT,
    tool             TEXT,
    hook_id          TEXT,
    description      TEXT    NOT NULL,
    authorized_label TEXT,
    rc_run_id        TEXT    REFERENCES rc_runs(run_id),
    status           TEXT    NOT NULL DEFAULT 'pending',
    created_at       INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    expires_at       INTEGER,
    claimed_at       INTEGER,
    claimed_by       BLOB,
    decided_at       INTEGER,
    decided_by       BLOB,
    decided_option   TEXT,
    remember_scope   TEXT,
    auto_reason      TEXT,
    cwd              TEXT,
    -- Verbatim source to run if allowed; NULL grants no execution on resume.
    exec_source      TEXT,
    exec_stdin       TEXT,
    -- Pre-authored block pair (`BlockId::to_key()`), filled in on approval execution.
    command_block_id TEXT,
    output_block_id  TEXT,
    -- 'turn' or 'session' when a block pair is linked.
    pair_owner       TEXT,
    continuation_epoch INTEGER
);
CREATE INDEX IF NOT EXISTS idx_approvals_status_created
    ON approvals(status, created_at);
CREATE INDEX IF NOT EXISTS idx_approvals_context_created
    ON approvals(context_id, created_at);

-- Ordered statement join per ask; CASCADE drops links without touching shared statements.
CREATE TABLE IF NOT EXISTS approval_ask_statements (
    request_id       TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    stmt_seq         INTEGER NOT NULL,
    statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
    PRIMARY KEY (request_id, stmt_seq)
);
CREATE INDEX IF NOT EXISTS idx_approval_ask_statements_digest
    ON approval_ask_statements(statement_digest);

-- Backstop trigger keeping terminal statuses immutable.
CREATE TRIGGER IF NOT EXISTS approvals_decided_is_immutable
BEFORE UPDATE OF status ON approvals
FOR EACH ROW WHEN OLD.status IN ('allowed', 'denied', 'expired', 'abandoned')
BEGIN
    SELECT RAISE(ABORT, 'approval already reached a terminal status; re-deciding is refused (guarantee 6)');
END;

CREATE TABLE IF NOT EXISTS approval_options (
    request_id TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    option_id  TEXT    NOT NULL,
    label      TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    PRIMARY KEY (request_id, seq)
);

-- Free-variable values captured at ask time (value IS NULL when unset).
CREATE TABLE IF NOT EXISTS approval_env (
    request_id TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    name       TEXT    NOT NULL,
    value      TEXT,
    PRIMARY KEY (request_id, seq)
);

-- Advisory signals tied to this ask (not a gate).
CREATE TABLE IF NOT EXISTS approval_signals (
    request_id  TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    source_kind TEXT    NOT NULL,
    source_id   TEXT,
    model_id    TEXT,
    weight_hash TEXT,
    stmt_seq    INTEGER,
    cmd_seq     INTEGER,
    label       TEXT,
    score       REAL,
    verdict     TEXT    NOT NULL,
    PRIMARY KEY (request_id, seq)
);

-- Append-only ledger of every claim/decide/expire/abandon/redeem/escalate attempt.
CREATE TABLE IF NOT EXISTS approval_events (
    request_id     TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL,
    kind           TEXT    NOT NULL,
    actor          BLOB,
    decided_option TEXT,
    remember_scope TEXT,
    auto_reason    TEXT,
    note           TEXT,
    created_at     INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    -- An `escalated` event's reviewer before and after; NULL on every
    -- other kind.
    from_reviewer  BLOB,
    to_reviewer    BLOB,
    PRIMARY KEY (request_id, seq)
);

-- Answers refused on an invariant (e.g. `self_approval`, see `docs/approval-identity.md`).
CREATE TABLE IF NOT EXISTS approval_refusals (
    request_id     TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL,
    reason         TEXT    NOT NULL,
    actor          BLOB,
    actor_context  BLOB,
    created_at     INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (request_id, seq)
);

-- Single-use consumption of an allowed ask (PRIMARY KEY prevents concurrent double-redemption).
CREATE TABLE IF NOT EXISTS approval_redemptions (
    request_id  TEXT    NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    redeemed_at INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);

-- Standing per-statement rules matched by (statement_digest, authorized_label).
-- No cascade on `learned_from`: rules outlive the ask that spawned them.
CREATE TABLE IF NOT EXISTS approval_rules (
    rule_id          TEXT    NOT NULL PRIMARY KEY,
    statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
    authorized_label TEXT    NOT NULL,
    context_id       BLOB,
    principal_id     BLOB,
    scope            TEXT    NOT NULL,
    allow            INTEGER NOT NULL,
    created_at       INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by       BLOB,
    learned_from     TEXT    REFERENCES approvals(request_id),
    revoked_at       INTEGER,
    actor_id         BLOB
);
-- Active rules index (revoked rules never shadow later ones).
CREATE INDEX IF NOT EXISTS idx_approval_rules_active
    ON approval_rules(statement_digest, authorized_label) WHERE revoked_at IS NULL;

-- Backstop rejecting allow-always rules on statements with free variables or unrecorded digests
-- (fail-closed via COALESCE(..., 1)); deny rules are permitted.
CREATE TRIGGER IF NOT EXISTS approval_rules_reject_free_variable_allow_rules
BEFORE INSERT ON approval_rules
FOR EACH ROW WHEN NEW.allow = 1 AND COALESCE(
    (SELECT has_free_vars FROM approval_statements WHERE statement_digest = NEW.statement_digest), 1
) = 1
BEGIN
    SELECT RAISE(ABORT, 'refusing an allow-always rule: statement has a free variable, or its digest is unrecorded (guarantee 3, fail-closed)');
END;

-- Durable monotonic change counter (singleton row enforced by CHECK (id = 1)).
CREATE TABLE IF NOT EXISTS ledger_generation (
    id         INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
    generation INTEGER NOT NULL
);
INSERT OR IGNORE INTO ledger_generation (id, generation) VALUES (1, 0);

-- Triggers atomically bump `ledger_generation` and stamp `approval_changes` inside the mutating txn.
CREATE TABLE IF NOT EXISTS approval_changes (
    request_id TEXT    NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    generation INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_approval_changes_generation ON approval_changes(generation);

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_approval_insert
AFTER INSERT ON approvals
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_approval_update
AFTER UPDATE ON approvals
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_event_insert
AFTER INSERT ON approval_events
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_rule_insert
AFTER INSERT ON approval_rules
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_rule_update
AFTER UPDATE ON approval_rules
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_rule_delete
AFTER DELETE ON approval_rules
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;

-- Rules keyed on a command family (e.g. "kj <verb> [<subcommand>]") rather than statement text.
-- Safe only for plain, unredirected, foreground commands (enforced by kernel policy).
CREATE TABLE IF NOT EXISTS approval_rule_families (
    rule_id      TEXT    NOT NULL PRIMARY KEY,
    family_key   TEXT    NOT NULL,
    allow        INTEGER NOT NULL CHECK (allow IN (0, 1)),
    scope        TEXT    NOT NULL,
    context_id   BLOB,
    principal_id BLOB,
    created_at   INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by   BLOB,
    learned_from TEXT    REFERENCES approvals(request_id),
    revoked_at   INTEGER,
    actor_id     BLOB
);
CREATE INDEX IF NOT EXISTS idx_approval_rule_families_active
    ON approval_rule_families(family_key) WHERE revoked_at IS NULL;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_family_insert
AFTER INSERT ON approval_rule_families
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_family_update
AFTER UPDATE ON approval_rule_families
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_family_delete
AFTER DELETE ON approval_rule_families
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;

-- Bumps generation when attaching a signal to an existing ask.
CREATE TRIGGER IF NOT EXISTS ledger_generation_bump_on_signal_insert
AFTER INSERT ON approval_signals
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;

-- ── rc run log (the "checklist of what ran") ────────────────────────
-- One row per accepted rc lifecycle. `script_count` records the discovered
-- source set before execution; fewer script rows mean the run stopped early.
-- It stays NULL when discovery or its recording fails. `intended_outcome`
-- freezes the requested finish while captured results or projections remain
-- unsettled; `outcome` and `finished_at` require those dependencies to settle.
-- `rc_dir` names the rc directory the run read, as it was named when it ran.
CREATE TABLE IF NOT EXISTS rc_runs (
    run_id       TEXT    NOT NULL PRIMARY KEY,
    context_id   BLOB    NOT NULL,
    rc_dir       TEXT    NOT NULL,
    verb         TEXT    NOT NULL,
    started_at   INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    finished_at  INTEGER,
    outcome      TEXT,
    intended_outcome TEXT,
    script_count INTEGER
);
CREATE INDEX IF NOT EXISTS idx_rc_runs_context_started
    ON rc_runs(context_id, started_at);
CREATE INDEX IF NOT EXISTS idx_rc_runs_unfinished_started
    ON rc_runs(started_at DESC) WHERE finished_at IS NULL;

-- One row per begun script, committed with its content-addressed body before
-- execution. A begun row without a retained result cannot prove which effects
-- occurred. The run owns its script rows; bodies can be shared across runs.
CREATE TABLE IF NOT EXISTS rc_run_scripts (
    run_id      TEXT    NOT NULL REFERENCES rc_runs(run_id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    path        TEXT    NOT NULL,
    body_sha256 TEXT    NOT NULL REFERENCES script_bodies(sha256),
    exit_code   INTEGER,
    started_at  INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    finished_at INTEGER,
    result_json TEXT,
    projected_at INTEGER,
    output_block_id TEXT,
    PRIMARY KEY (run_id, seq)
);
-- Content-addressed rc script bodies (shared across runs, no cascade).
CREATE TABLE IF NOT EXISTS script_bodies (
    sha256       TEXT    NOT NULL PRIMARY KEY,
    body         TEXT    NOT NULL,
    first_seen_at INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);

-- One row per council decision on a shell submission (`request_id` is NULL when no ask was raised).
CREATE TABLE IF NOT EXISTS council_decisions (
    decision_id       BLOB    NOT NULL PRIMARY KEY,
    request_id        TEXT    REFERENCES approvals(request_id),
    context_id        BLOB    NOT NULL,
    principal_id      BLOB    NOT NULL,
    submission_digest TEXT    NOT NULL,
    spec_id           TEXT    NOT NULL,
    spec_name         TEXT    NOT NULL,
    server_model      TEXT    NOT NULL,
    weight_hash       TEXT    NOT NULL,
    tokenizer_hash    TEXT    NOT NULL,
    template          TEXT    NOT NULL,
    engine            TEXT    NOT NULL,
    pool_method       TEXT    NOT NULL,
    pool_weights      TEXT    NOT NULL,
    allow_at          REAL,
    mass_floor        REAL,
    require_agree     INTEGER,
    deadline_ms       INTEGER NOT NULL,
    outcome           TEXT    NOT NULL,
    miss_cause        TEXT,
    agree             INTEGER,
    spread            REAL,
    control_text_hits INTEGER NOT NULL,
    queue_ms          INTEGER NOT NULL,
    ms                INTEGER NOT NULL,
    house_rules_head  TEXT,
    bump_flavor       TEXT,
    seat_bump         TEXT,
    advisory          INTEGER NOT NULL DEFAULT 0 CHECK (advisory IN (0, 1)),
    created_at        INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    CHECK ((outcome = 'miss') = (miss_cause IS NOT NULL)),
    CHECK (
        (allow_at IS NULL) = (mass_floor IS NULL)
        AND (allow_at IS NULL) = (require_agree IS NULL)
    ),
    CHECK (require_agree IS NULL OR require_agree IN (0, 1)),
    CHECK ((agree IS NULL) = (spread IS NULL)),
    CHECK (agree IS NULL OR agree IN (0, 1))
);
CREATE INDEX IF NOT EXISTS idx_council_decisions_request
    ON council_decisions(request_id, created_at DESC, decision_id DESC)
    WHERE request_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_council_decisions_context
    ON council_decisions(context_id, created_at DESC, decision_id DESC);

-- One row per read of one decision. `context_id` is NULL for a read of the
-- spec alone. `expected_head` is the head the kernel expected the context
-- to be at when it asked.
CREATE TABLE IF NOT EXISTS council_reads (
    decision_id     BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    read_idx        INTEGER NOT NULL,
    context_id      BLOB,
    snapshot        TEXT    NOT NULL,
    expected_head   TEXT,
    rendered_hash   TEXT    NOT NULL,
    PRIMARY KEY (decision_id, read_idx)
);

-- One row per read and choice, score, or noul question. `confidence` is
-- NULL for noul, which has none.
CREATE TABLE IF NOT EXISTS council_read_questions (
    decision_id BLOB    NOT NULL,
    read_idx    INTEGER NOT NULL,
    question_id TEXT    NOT NULL,
    mass        REAL    NOT NULL,
    confidence  REAL,
    PRIMARY KEY (decision_id, read_idx, question_id),
    FOREIGN KEY (decision_id, read_idx)
        REFERENCES council_reads(decision_id, read_idx) ON DELETE CASCADE
);

-- One row per read, question, and option: the raw log probability and the
-- probability derived from it.
CREATE TABLE IF NOT EXISTS council_read_options (
    decision_id BLOB    NOT NULL,
    read_idx    INTEGER NOT NULL,
    question_id TEXT    NOT NULL,
    option      TEXT    NOT NULL,
    logprob     REAL    NOT NULL,
    probability REAL    NOT NULL,
    PRIMARY KEY (decision_id, read_idx, question_id, option),
    FOREIGN KEY (decision_id, read_idx, question_id)
        REFERENCES council_read_questions(decision_id, read_idx, question_id) ON DELETE CASCADE
);

-- One row per pooled question and option.
CREATE TABLE IF NOT EXISTS council_pooled (
    decision_id BLOB NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    question_id TEXT NOT NULL,
    option      TEXT NOT NULL,
    probability REAL NOT NULL,
    PRIMARY KEY (decision_id, question_id, option)
);

-- One row per read and text question: what that read's model wrote.
CREATE TABLE IF NOT EXISTS council_described (
    decision_id BLOB    NOT NULL,
    read_idx    INTEGER NOT NULL,
    question_id TEXT    NOT NULL,
    body        TEXT    NOT NULL,
    PRIMARY KEY (decision_id, read_idx, question_id),
    FOREIGN KEY (decision_id, read_idx)
        REFERENCES council_reads(decision_id, read_idx) ON DELETE CASCADE
);

-- Each place the server found control text, in the server's order.
-- `location` is `state`, `spec`, `context:<id>:system`, or
-- `context:<id>:turn:<n>`.
CREATE TABLE IF NOT EXISTS council_control_text (
    decision_id BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    location    TEXT    NOT NULL,
    token       TEXT    NOT NULL,
    PRIMARY KEY (decision_id, seq)
);

-- One row per program a council-decided submission runs.
CREATE TABLE IF NOT EXISTS council_programs (
    decision_id         BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    seq                 INTEGER NOT NULL,
    statement_idx       INTEGER NOT NULL,
    command             TEXT    NOT NULL,
    language            TEXT    NOT NULL,
    path                TEXT,
    sha256              TEXT,
    imports_not_shown   TEXT    NOT NULL DEFAULT '',
    unread_cause        TEXT,
    program_decision_id BLOB    REFERENCES council_decisions(decision_id),
    PRIMARY KEY (decision_id, seq),
    CHECK ((unread_cause IS NULL) = (program_decision_id IS NOT NULL))
);

-- The submission list excludes a program's own decision by probing this
-- table's `program_decision_id`, so that direction needs an index of its
-- own: the primary key covers only `(decision_id, seq)`.
CREATE INDEX IF NOT EXISTS idx_council_programs_program_decision
    ON council_programs(program_decision_id);

-- One row per guardian decision that parsed (`docs/approval-identity.md`).
CREATE TABLE IF NOT EXISTS council_assessments (
    decision_id        BLOB NOT NULL PRIMARY KEY REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    verdict            TEXT NOT NULL,
    risk_level         TEXT NOT NULL,
    user_authorization TEXT NOT NULL,
    rationale          TEXT NOT NULL
);

-- What a model judge read and said, by CAS hash, so a replay can re-judge.
CREATE TABLE IF NOT EXISTS council_evidence (
    decision_id BLOB NOT NULL PRIMARY KEY REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    system_hash TEXT NOT NULL,
    prompt_hash TEXT NOT NULL,
    reply_hash  TEXT,
    served_model TEXT
);

-- Post-decision observations of `council-<character>` contexts.
CREATE TABLE IF NOT EXISTS council_observations (
    observation_id  BLOB    NOT NULL PRIMARY KEY,
    decision_id     BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    reviewer_label  TEXT    NOT NULL,
    reviewer_context_id BLOB,
    spec_name       TEXT    NOT NULL,
    spec_id         TEXT    NOT NULL,
    server_model    TEXT    NOT NULL,
    weight_hash     TEXT    NOT NULL,
    tokenizer_hash  TEXT    NOT NULL,
    template        TEXT    NOT NULL,
    engine          TEXT    NOT NULL,
    outcome         TEXT    NOT NULL,
    choice          TEXT,
    miss_cause      TEXT,
    snapshot        TEXT,
    expected_head   TEXT,
    queue_ms        INTEGER NOT NULL,
    ms              INTEGER NOT NULL,
    created_at      INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    CHECK ((outcome = 'miss') = (miss_cause IS NOT NULL)),
    CHECK ((outcome = 'miss') = (choice IS NULL))
);
CREATE INDEX IF NOT EXISTS idx_council_observations_decision
    ON council_observations(decision_id, created_at, observation_id);

-- One row per observation and question. `confidence` is NULL for noul.
CREATE TABLE IF NOT EXISTS council_observation_questions (
    observation_id BLOB NOT NULL REFERENCES council_observations(observation_id) ON DELETE CASCADE,
    question_id    TEXT NOT NULL,
    mass           REAL NOT NULL,
    confidence     REAL,
    PRIMARY KEY (observation_id, question_id)
);

-- One row per observation, question, and option: the raw log probability
-- and the probability derived from it.
CREATE TABLE IF NOT EXISTS council_observation_options (
    observation_id BLOB NOT NULL,
    question_id    TEXT NOT NULL,
    option         TEXT NOT NULL,
    logprob        REAL NOT NULL,
    probability    REAL NOT NULL,
    PRIMARY KEY (observation_id, question_id, option),
    FOREIGN KEY (observation_id, question_id)
        REFERENCES council_observation_questions(observation_id, question_id) ON DELETE CASCADE
);

-- One row per character on a decision's reviewer chain that has no
-- `council-<character>` context, in chain order. A skip is not a miss.
CREATE TABLE IF NOT EXISTS council_reviewer_skips (
    decision_id    BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL,
    principal_id   BLOB    NOT NULL,
    character_name TEXT    NOT NULL,
    PRIMARY KEY (decision_id, seq)
);
"#;

/// Create every table, index, and trigger owned by this crate that the
/// database lacks, and apply additive column migrations needed on existing
/// ledgers. Safe to call on every process start.
pub fn create_schema(conn: &Connection) -> SqliteResult<()> {
    conn.execute_batch(DDL)?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_rc_run_scripts_pending_projection
         ON rc_run_scripts(run_id, seq) WHERE result_json IS NOT NULL AND projected_at IS NULL;",
    )?;
    let has_advisory: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('council_decisions') WHERE name = 'advisory')",
        [],
        |row| row.get(0),
    )?;
    if !has_advisory {
        conn.execute_batch(
            "ALTER TABLE council_decisions
             ADD COLUMN advisory INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS council_decisions_advisory_check_insert
         BEFORE INSERT ON council_decisions
         WHEN NEW.advisory NOT IN (0, 1)
         BEGIN
             SELECT RAISE(ABORT, 'council_decisions.advisory must be 0 or 1');
         END;
         CREATE TRIGGER IF NOT EXISTS council_decisions_advisory_check_update
         BEFORE UPDATE OF advisory ON council_decisions
         WHEN NEW.advisory NOT IN (0, 1)
         BEGIN
             SELECT RAISE(ABORT, 'council_decisions.advisory must be 0 or 1');
         END;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_schema_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        create_schema(&conn).unwrap();
    }

    #[test]
    fn pre_migration_council_decisions_gains_advisory_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE approvals (
                 request_id TEXT NOT NULL PRIMARY KEY,
                 context_id BLOB NOT NULL DEFAULT X'',
                 status     TEXT NOT NULL DEFAULT 'pending',
                 created_at INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE council_decisions (
                 decision_id       BLOB    NOT NULL PRIMARY KEY,
                 request_id        TEXT    REFERENCES approvals(request_id),
                 context_id        BLOB    NOT NULL,
                 principal_id      BLOB    NOT NULL,
                 submission_digest TEXT    NOT NULL,
                 spec_id           TEXT    NOT NULL,
                 spec_name         TEXT    NOT NULL,
                 server_model      TEXT    NOT NULL,
                 weight_hash       TEXT    NOT NULL,
                 tokenizer_hash    TEXT    NOT NULL,
                 template          TEXT    NOT NULL,
                 engine            TEXT    NOT NULL,
                 pool_method       TEXT    NOT NULL,
                 pool_weights      TEXT    NOT NULL,
                 allow_at          REAL,
                 mass_floor        REAL,
                 require_agree     INTEGER,
                 deadline_ms       INTEGER NOT NULL,
                 outcome           TEXT    NOT NULL,
                 miss_cause        TEXT,
                 agree             INTEGER,
                 spread            REAL,
                 control_text_hits INTEGER NOT NULL,
                 queue_ms          INTEGER NOT NULL,
                 ms                INTEGER NOT NULL,
                 house_rules_head  TEXT,
                 bump_flavor       TEXT,
                 seat_bump         TEXT,
                 created_at        INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO council_decisions (
                 decision_id, context_id, principal_id, submission_digest, spec_id, spec_name,
                 server_model, weight_hash, tokenizer_hash, template, engine, pool_method,
                 pool_weights, deadline_ms, outcome, control_text_hits, queue_ms, ms
             ) VALUES (X'01', X'02', X'03', 'd', 's', 'guardian', 'm', '', '', '', 'mock',
                       'none', 'none', 1000, 'allow', 0, 0, 1);",
        )
        .unwrap();

        create_schema(&conn).unwrap();
        create_schema(&conn).unwrap();

        let advisory: i64 = conn
            .query_row("SELECT advisory FROM council_decisions WHERE decision_id = X'01'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(advisory, 0, "pre-existing rows default to advisory = 0");
        assert!(
            conn.execute("UPDATE council_decisions SET advisory = 2 WHERE decision_id = X'01'", []).is_err(),
            "migrated table trigger must reject advisory = 2"
        );

        let fresh = Connection::open_in_memory().unwrap();
        create_schema(&fresh).unwrap();
        assert!(
            fresh.execute(
                "INSERT INTO council_decisions (
                     decision_id, context_id, principal_id, submission_digest, spec_id, spec_name,
                     server_model, weight_hash, tokenizer_hash, template, engine, pool_method,
                     pool_weights, deadline_ms, outcome, control_text_hits, queue_ms, ms, advisory
                 ) VALUES (X'01', X'02', X'03', 'd', 's', 'guardian', 'm', '', '', '', 'mock',
                           'none', 'none', 1000, 'allow', 0, 0, 1, 2)",
                [],
            )
            .is_err(),
            "fresh schema CHECK constraint must keep advisory in (0, 1)"
        );
    }

    fn rc_runs_columns(conn: &Connection) -> Vec<String> {
        conn.prepare("PRAGMA table_info(rc_runs)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<SqliteResult<Vec<String>>>()
            .unwrap()
    }

    /// A fresh store names the rc directory a run read `rc_dir`.
    ///
    /// Falsified by a `context_type` column in `DDL`.
    #[test]
    fn a_fresh_store_records_the_rc_dir_of_a_run() {
        let ddl = Connection::open_in_memory().unwrap();
        ddl.execute_batch(DDL).unwrap();
        let columns = rc_runs_columns(&ddl);
        assert!(columns.iter().any(|c| c == "rc_dir"), "DDL names the column rc_dir: {columns:?}");
        assert!(!columns.iter().any(|c| c == "context_type"), "{columns:?}");

        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        assert_eq!(rc_runs_columns(&conn), columns, "a fresh ledger has the DDL");
    }

    #[test]
    fn every_table_this_module_claims_actually_exists() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        for table in [
            "approval_statements",
            "approval_statement_commands",
            "approval_statement_args",
            "approval_statement_redirects",
            "approval_statement_vars",
            "approvals",
            "approval_ask_statements",
            "approval_options",
            "approval_env",
            "approval_signals",
            "approval_events",
            "approval_redemptions",
            "approval_rules",
            "ledger_generation",
            "rc_runs",
            "rc_run_scripts",
            "script_bodies",
        ] {
            let found: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(found, 1, "table {table} must exist after migrate()");
        }
    }

    /// `status` (and `origin`) carry no `CHECK` on a fresh database — see
    /// the growable-value-set rule in `DDL`'s doc comment. `ApprovalStatus`
    /// in `types.rs` owns the value set at the one write path instead;
    /// this pins that the schema itself no longer duplicates that job, so
    /// a value `ApprovalStatus` has not caught yet is never silently
    /// rejected by a constraint the Rust type doesn't know about.
    #[test]
    fn status_column_accepts_a_value_no_check_constrains() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO approvals (request_id, context_id, principal_id, origin, description)
             VALUES ('r1', X'01', X'02', 'shell_gate', 'x')",
            [],
        )
        .unwrap();
        conn.execute("UPDATE approvals SET status = 'sideways' WHERE request_id = 'r1'", [])
            .expect("no CHECK constrains status any more");
    }

    /// The other filed item, fixed here: a DENY rule for a free-variable
    /// statement must be permitted at the schema level too (Rust-side
    /// coverage lives in `rules::tests`) — a standing deny can only ever
    /// make the gate more conservative for that shape.
    #[test]
    fn trigger_permits_a_deny_rule_for_a_free_variable_statement() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm ${TARGET}', 'command', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, scope, allow)
             VALUES ('r1', 'd1', 'rm target', 'always', 0)",
            [],
        )
        .expect("a deny rule for a free-variable statement must be permitted");
    }

    #[test]
    fn trigger_still_refuses_an_allow_rule_for_a_free_variable_statement() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm ${TARGET}', 'command', 1)",
            [],
        )
        .unwrap();
        let err = conn
            .execute(
                "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, scope, allow)
                 VALUES ('r1', 'd1', 'rm target', 'always', 1)",
                [],
            )
            .unwrap_err();
        assert!(err.to_string().contains("guarantee 3"), "expected the trigger's message, got: {err}");
    }

    /// A `plain` argument carries its text; a half-state row is refused.
    #[test]
    fn a_plain_argument_with_no_text_is_refused() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
                 VALUES ('d1', 'rm x', 'command', 0);
             INSERT INTO approval_statement_commands (statement_digest, cmd_seq, name, backgrounded)
                 VALUES ('d1', 0, 'rm', 0);",
        )
        .unwrap();

        let err = conn
            .execute(
                "INSERT INTO approval_statement_args (statement_digest, cmd_seq, arg_seq, value_kind, value_text)
                 VALUES ('d1', 0, 0, 'plain', NULL)",
                [],
            )
            .unwrap_err();
        assert!(err.to_string().contains("CHECK"), "{err}");
    }
}
