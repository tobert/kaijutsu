//! DDL and idempotent migration for the approval ledger.
//!
//! `migrate` is the single schema entry point (safe to call on every process start).
//! Statements are content-addressed in `approval_statements` keyed by `statement_digest`;
//! `approval_ask_statements` joins asks to their ordered statement lists (`(request_id, stmt_seq)`).
//! `approval_events` is an append-only ledger of every claim/decide/expire/abandon attempt
//! alongside the mutable `approvals` snapshot.

use rusqlite::{Connection, OptionalExtension, Result as SqliteResult};

/// Schema DDL applied in dependency order (`IF NOT EXISTS` throughout).
///
/// New columns/changes on existing tables need explicit `ALTER TABLE` steps in [`migrate`].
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

/// Idempotently creates and migrates every table, index, and trigger owned by this crate.
/// Preserves the caller's `PRAGMA foreign_keys` and `PRAGMA legacy_alter_table` settings.
pub fn migrate(conn: &Connection) -> SqliteResult<()> {
    drop_triggers_that_do_not_stamp(conn)?;
    rename_table_if_present(conn, "council_voice_skips", "council_reviewer_skips")?;
    conn.execute_batch(DDL)?;
    // Before the rebuild, not after: a rebuild spec copies a named column
    // list, so any column an old database is missing has to exist before
    // that copy runs or the SELECT names a column that is not there.
    add_columns_if_missing(conn, "approvals", APPROVALS_ADDED_COLUMNS)?;
    add_columns_if_missing(conn, "approval_events", &[("from_reviewer", "BLOB"), ("to_reviewer", "BLOB")])?;
    add_columns_if_missing(conn, "approval_rules", &[("actor_id", "BLOB")])?;
    add_columns_if_missing(conn, "approval_rule_families", &[("actor_id", "BLOB")])?;
    rename_columns_if_present(
        conn,
        &[
            ("council_decisions", "seat_head", "house_rules_head"),
            ("council_observations", "seat_label", "reviewer_label"),
            ("council_observations", "seat_context_id", "reviewer_context_id"),
            ("council_observations", "voice_label", "reviewer_label"),
            ("council_observations", "voice_context_id", "reviewer_context_id"),
            ("council_reads", "rendered_sha256", "rendered_hash"),
            // An old row keeps the directory name it ran under.
            ("rc_runs", "context_type", "rc_dir"),
        ],
    )?;
    add_columns_if_missing(conn, "council_decisions", &[("house_rules_head", "TEXT"), ("bump_flavor", "TEXT")])?;
    add_columns_if_missing(conn, "council_evidence", &[("served_model", "TEXT")])?;
    add_seat_bump_column_if_missing(conn)?;
    add_rc_runs_script_count_column_if_missing(conn)?;
    add_rc_runs_intended_outcome_column_if_missing(conn)?;
    add_rc_run_script_settlement_columns_if_missing(conn)?;
    if drop_legacy_value_enum_checks(conn)? {
        // A rebuilt table's indexes and triggers were dropped along with
        // it. A second `DDL` pass puts them back; every other statement is
        // `IF NOT EXISTS` and no-ops. Conditional because a normal start
        // rebuilds nothing and should not pay for a second pass.
        conn.execute_batch(DDL)?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_rc_run_scripts_pending_projection
         ON rc_run_scripts(run_id, seq) WHERE result_json IS NOT NULL AND projected_at IS NULL;",
    )?;
    Ok(())
}

/// The generation triggers that also stamp `approval_changes`. A database
/// created before the stamp has these names with a body that only bumps;
/// `CREATE TRIGGER IF NOT EXISTS` would keep that body, so they are dropped
/// first and `DDL` recreates them.
const STAMPING_TRIGGERS: &[&str] = &[
    "ledger_generation_bump_on_approval_insert",
    "ledger_generation_bump_on_approval_update",
    "ledger_generation_bump_on_event_insert",
    "ledger_generation_bump_on_signal_insert",
];

fn drop_triggers_that_do_not_stamp(conn: &Connection) -> SqliteResult<()> {
    for name in STAMPING_TRIGGERS {
        let sql: Option<String> = conn
            .query_row("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1", [name], |row| row.get(0))
            .optional()?;
        if sql.is_some_and(|sql| !sql.contains("approval_changes")) {
            conn.execute_batch(&format!("DROP TRIGGER {name}"))?;
        }
    }
    Ok(())
}

/// Columns added to `approvals` after initial release (`ALTER TABLE` avoids rebuild cascades).
const APPROVALS_ADDED_COLUMNS: &[(&str, &str)] = &[
    ("actor_id", "BLOB"),
    ("reviewer_id", "BLOB"),
    ("cwd", "TEXT"),
    ("exec_source", "TEXT"),
    ("exec_stdin", "TEXT"),
    ("command_block_id", "TEXT"),
    ("output_block_id", "TEXT"),
    ("pair_owner", "TEXT"),
    ("continuation_epoch", "INTEGER"),
];

/// Renames each `(table, old, new)` column whose old name is still there and
/// whose new name is not, with `ALTER TABLE ... RENAME COLUMN`. SQLite
/// rewrites the indexes, triggers, and views that name the column, and the
/// rows keep their values.
fn rename_columns_if_present(conn: &Connection, renames: &[(&str, &str, &str)]) -> SqliteResult<()> {
    for (table, old, new) in renames {
        let existing: Vec<String> = conn
            .prepare(&format!("PRAGMA table_info({table})"))?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<SqliteResult<Vec<String>>>()?;
        if existing.iter().any(|name| name == old) && !existing.iter().any(|name| name == new) {
            conn.execute_batch(&format!("ALTER TABLE {table} RENAME COLUMN {old} TO {new}"))?;
        }
    }
    Ok(())
}

/// Renames `old` to `new` when `old` exists and `new` does not, so rows
/// written under the old name survive. Runs before `DDL`, which would
/// otherwise create `new` empty beside `old`.
fn rename_table_if_present(conn: &Connection, old: &str, new: &str) -> SqliteResult<()> {
    let has = |name: &str| -> SqliteResult<bool> {
        conn.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [name], |row| {
            row.get(0)
        })
    };
    if has(old)? && !has(new)? {
        conn.execute_batch(&format!("ALTER TABLE {old} RENAME TO {new}"))?;
    }
    Ok(())
}

/// Adds each of `columns` (name, type) that `table` lacks, with
/// `ALTER TABLE ... ADD COLUMN`. Existing rows read the new column as NULL.
/// Add `council_decisions.seat_bump` and fill it for the rows written
/// before it, once. Those rows read as bumps when no ask links a shell
/// decision that did not pass, named as the gate named them; a gate fault
/// among them reads as a bump, which the column now prevents.
fn add_seat_bump_column_if_missing(conn: &Connection) -> SqliteResult<()> {
    let present: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('council_decisions') WHERE name = 'seat_bump')",
        [],
        |row| row.get(0),
    )?;
    if present {
        return Ok(());
    }
    conn.execute_batch(
        "ALTER TABLE council_decisions ADD COLUMN seat_bump TEXT;
         UPDATE council_decisions AS d SET seat_bump = COALESCE(
             d.bump_flavor,
             (SELECT pd.bump_flavor FROM council_programs p
                JOIN council_decisions pd ON pd.decision_id = p.program_decision_id
               WHERE p.decision_id = d.decision_id AND pd.outcome = 'bump' ORDER BY p.seq LIMIT 1),
             CASE d.outcome WHEN 'miss' THEN 'unjudged' WHEN 'ask' THEN 'control_text'
                            WHEN 'report' THEN 'control_text' END,
             (SELECT CASE WHEN p.unread_cause IS NOT NULL THEN 'unread' ELSE 'unjudged' END
                FROM council_programs p
                LEFT JOIN council_decisions pd ON pd.decision_id = p.program_decision_id
               WHERE p.decision_id = d.decision_id AND (p.unread_cause IS NOT NULL OR pd.outcome != 'allow')
               ORDER BY p.seq LIMIT 1))
          WHERE d.request_id IS NULL
            AND NOT EXISTS (SELECT 1 FROM council_programs p WHERE p.program_decision_id = d.decision_id);",
    )
}

fn add_columns_if_missing(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> SqliteResult<()> {
    let existing: Vec<String> = conn
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<SqliteResult<Vec<String>>>()?;
    for (column, ty) in columns {
        if !existing.iter().any(|name| name == column) {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ty}"))?;
        }
    }
    Ok(())
}

/// Table rebuild spec to drop legacy value-enum `CHECK` constraints.
/// `legacy_check` must uniquely match the retired constraint (not bare `"CHECK"`,
/// so plain/redacted consistency checks survive).
struct ValueEnumRebuildSpec {
    table: &'static str,
    legacy_check: &'static str,
    body: &'static str,
    columns: &'static str,
}

/// Parents before children, matching the order `DDL` declares them in:
/// `approval_statement_commands`/`_args`/`_redirects`/`_vars` reference
/// `approval_statements`; `approvals` references `rc_runs`;
/// `approval_signals` and `approval_events` reference `approvals`;
/// `approval_rules` references both `approval_statements` and `approvals`.
/// Each spec's create/copy/drop/rename cycle completes before the next one
/// starts, so a child's `REFERENCES` target already exists, under its
/// final name, by the time SQLite resolves it.
const VALUE_ENUM_REBUILD_SPECS: &[ValueEnumRebuildSpec] = &[
    ValueEnumRebuildSpec {
        table: "approval_statements",
        legacy_check: "CHECK (has_free_vars IN (",
        body: "statement_digest TEXT    NOT NULL PRIMARY KEY,
            rendered          TEXT    NOT NULL,
            statement_kind    TEXT    NOT NULL,
            has_free_vars     INTEGER NOT NULL,
            created_at        INTEGER NOT NULL
                DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))",
        columns: "statement_digest, rendered, statement_kind, has_free_vars, created_at",
    },
    ValueEnumRebuildSpec {
        table: "approval_statement_commands",
        legacy_check: "CHECK (backgrounded IN (",
        body: "statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
            cmd_seq          INTEGER NOT NULL,
            name             TEXT    NOT NULL,
            backgrounded     INTEGER NOT NULL,
            PRIMARY KEY (statement_digest, cmd_seq)",
        columns: "statement_digest, cmd_seq, name, backgrounded",
    },
    ValueEnumRebuildSpec {
        table: "approval_statement_args",
        legacy_check: "CHECK (value_kind IN (",
        body: "statement_digest TEXT    NOT NULL,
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
            )",
        columns: "statement_digest, cmd_seq, arg_seq, value_kind, value_text, redact_kind, fingerprint",
    },
    ValueEnumRebuildSpec {
        table: "approval_statement_redirects",
        legacy_check: "CHECK (value_kind IN (",
        body: "statement_digest TEXT    NOT NULL,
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
            )",
        columns: "statement_digest, cmd_seq, redir_seq, op, value_kind, value_text, redact_kind, fingerprint",
    },
    ValueEnumRebuildSpec {
        table: "approval_statement_vars",
        legacy_check: "CHECK (binding IN (",
        body: "statement_digest TEXT NOT NULL,
            name             TEXT NOT NULL,
            binding          TEXT NOT NULL,
            PRIMARY KEY (statement_digest, name),
            FOREIGN KEY (statement_digest) REFERENCES approval_statements(statement_digest)",
        columns: "statement_digest, name, binding",
    },
    ValueEnumRebuildSpec {
        table: "rc_runs",
        legacy_check: "CHECK (outcome IS NULL OR outcome IN (",
        body: "run_id       TEXT    NOT NULL PRIMARY KEY,
            context_id   BLOB    NOT NULL,
            rc_dir       TEXT    NOT NULL,
            verb         TEXT    NOT NULL,
            started_at   INTEGER NOT NULL
                DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
            finished_at  INTEGER,
            outcome      TEXT,
            intended_outcome TEXT,
            script_count INTEGER",
        columns: "run_id, context_id, rc_dir, verb, started_at, finished_at, outcome, intended_outcome, script_count",
    },
    ValueEnumRebuildSpec {
        table: "approvals",
        legacy_check: "CHECK (origin IN (",
        body: "request_id       TEXT    NOT NULL PRIMARY KEY,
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
            exec_source      TEXT,
            exec_stdin       TEXT,
            command_block_id TEXT,
            output_block_id  TEXT,
            pair_owner       TEXT,
            continuation_epoch INTEGER",
        columns: "request_id, context_id, actor_id, reviewer_id, principal_id, origin, instance, tool, hook_id, description, \
            authorized_label, rc_run_id, status, created_at, expires_at, claimed_at, claimed_by, \
            decided_at, decided_by, decided_option, remember_scope, auto_reason, cwd, exec_source, exec_stdin, \
            command_block_id, output_block_id, pair_owner, continuation_epoch",
    },
    ValueEnumRebuildSpec {
        table: "approval_signals",
        legacy_check: "CHECK (source_kind IN (",
        body: "request_id  TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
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
            PRIMARY KEY (request_id, seq)",
        columns: "request_id, seq, source_kind, source_id, model_id, weight_hash, stmt_seq, cmd_seq, \
            label, score, verdict",
    },
    ValueEnumRebuildSpec {
        table: "approval_events",
        legacy_check: "CHECK (kind IN (",
        body: "request_id     TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
            seq            INTEGER NOT NULL,
            kind           TEXT    NOT NULL,
            actor          BLOB,
            decided_option TEXT,
            remember_scope TEXT,
            auto_reason    TEXT,
            note           TEXT,
            created_at     INTEGER NOT NULL
                DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
            from_reviewer  BLOB,
            to_reviewer    BLOB,
            PRIMARY KEY (request_id, seq)",
        columns: "request_id, seq, kind, actor, decided_option, remember_scope, auto_reason, note, created_at, \
            from_reviewer, to_reviewer",
    },
    ValueEnumRebuildSpec {
        table: "approval_rules",
        legacy_check: "CHECK (scope IN (",
        body: "rule_id          TEXT    NOT NULL PRIMARY KEY,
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
            actor_id         BLOB",
        columns: "rule_id, statement_digest, authorized_label, context_id, principal_id, scope, allow, \
            created_at, created_by, learned_from, revoked_at, actor_id",
    },
];

/// Rebuilds tables carrying legacy value-enum `CHECK` constraints.
///
/// Temporarily disables `PRAGMA foreign_keys` (so `DROP TABLE approvals` does
/// not fire `ON DELETE CASCADE` on child tables) and enables `PRAGMA legacy_alter_table`
/// (so SQLite does not reject renaming `approval_statements` while triggers on other
/// tables reference it), then verifies `PRAGMA foreign_key_check` before committing
/// and restores both PRAGMAs on return.
///
/// Returns `true` if any table was rebuilt (caller must re-run `DDL` to recreate
/// dropped indexes and triggers).
fn drop_legacy_value_enum_checks(conn: &Connection) -> SqliteResult<bool> {
    let mut any_needed = false;
    for spec in VALUE_ENUM_REBUILD_SPECS {
        if spec_still_applies(conn, spec)? {
            any_needed = true;
            break;
        }
    }
    if !any_needed {
        return Ok(false);
    }

    let foreign_keys_were_on: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    let legacy_alter_table_was_on: i64 = conn.query_row("PRAGMA legacy_alter_table", [], |row| row.get(0))?;
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA legacy_alter_table = ON;")?;
    let rebuilt = rebuild_all_value_enum_tables(conn);
    let restore_sql = format!(
        "PRAGMA foreign_keys = {}; PRAGMA legacy_alter_table = {};",
        if foreign_keys_were_on != 0 { "ON" } else { "OFF" },
        if legacy_alter_table_was_on != 0 { "ON" } else { "OFF" },
    );
    let restored = conn.execute_batch(&restore_sql);

    match (rebuilt, restored) {
        (Ok(()), Ok(())) => Ok(true),
        (Err(e), _) => Err(e),
        (Ok(()), Err(e)) => Err(e),
    }
}

/// Whether `spec.table`'s stored schema still carries its legacy `CHECK`.
/// `false` both when the table has moved past it and when the table does
/// not exist yet — nothing to rebuild either way.
fn spec_still_applies(conn: &Connection, spec: &ValueEnumRebuildSpec) -> SqliteResult<bool> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [spec.table],
            |row| row.get(0),
        )
        .optional()?;
    Ok(sql.is_some_and(|sql| sql.contains(spec.legacy_check)))
}

/// Run every spec's rebuild inside one transaction — a mid-list failure
/// must leave every table on whichever shape it already had, not half
/// rebuilt — then refuse to commit if anything was left dangling.
fn rebuild_all_value_enum_tables(conn: &Connection) -> SqliteResult<()> {
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let outcome = (|| -> SqliteResult<()> {
        for spec in VALUE_ENUM_REBUILD_SPECS {
            if spec_still_applies(conn, spec)? {
                rebuild_one_value_enum_table(conn, spec)?;
            }
        }
        let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let table: String = row.get(0)?;
            // `migrate` returns a plain `rusqlite::Error`, which has no
            // general-purpose "custom message" variant without the `vtab`
            // feature this crate does not enable — `InvalidColumnType` is
            // the same carry-a-message idiom already used elsewhere in
            // this crate (`ask.rs`'s `sql_err`) for the same reason.
            return Err(rusqlite::Error::InvalidColumnType(
                0,
                format!("dropping a value-enum CHECK left a dangling foreign key on {table}; refusing to commit the rebuild"),
                rusqlite::types::Type::Text,
            ));
        }
        Ok(())
    })();

    match &outcome {
        Ok(()) => conn.execute_batch("COMMIT;")?,
        Err(_) => {
            let _ = conn.execute_batch("ROLLBACK;");
        }
    }
    outcome
}

/// Rebuild one table: copy every row into a same-shaped table without
/// `spec.legacy_check`, drop the original, rename the copy into its
/// place. Foreign key enforcement and the surrounding transaction are the
/// caller's responsibility.
fn rebuild_one_value_enum_table(conn: &Connection, spec: &ValueEnumRebuildSpec) -> SqliteResult<()> {
    let staging = format!("{}__check_drop", spec.table);
    conn.execute_batch(&format!(
        "CREATE TABLE {staging} (\n{body}\n);
         INSERT INTO {staging} ({columns})
             SELECT {columns} FROM {table};
         DROP TABLE {table};
         ALTER TABLE {staging} RENAME TO {table};",
        body = spec.body,
        columns = spec.columns,
        table = spec.table,
    ))
}

fn add_rc_runs_script_count_column_if_missing(conn: &Connection) -> SqliteResult<()> {
    let has_column = conn
        .prepare("PRAGMA table_info(rc_runs)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<SqliteResult<Vec<String>>>()?
        .iter()
        .any(|name| name == "script_count");
    if !has_column {
        conn.execute_batch("ALTER TABLE rc_runs ADD COLUMN script_count INTEGER")?;
    }
    Ok(())
}

fn add_rc_runs_intended_outcome_column_if_missing(conn: &Connection) -> SqliteResult<()> {
    let has_column = conn
        .prepare("PRAGMA table_info(rc_runs)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<SqliteResult<Vec<String>>>()?
        .iter()
        .any(|name| name == "intended_outcome");
    if !has_column {
        conn.execute_batch("ALTER TABLE rc_runs ADD COLUMN intended_outcome TEXT")?;
    }
    Ok(())
}

fn add_rc_run_script_settlement_columns_if_missing(conn: &Connection) -> SqliteResult<()> {
    let existing: Vec<String> = conn
        .prepare("PRAGMA table_info(rc_run_scripts)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<SqliteResult<Vec<String>>>()?;
    for (column, ty) in [("result_json", "TEXT"), ("projected_at", "INTEGER"), ("output_block_id", "TEXT")] {
        if !existing.iter().any(|name| name == column) {
            conn.execute_batch(&format!("ALTER TABLE rc_run_scripts ADD COLUMN {column} {ty}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
    }

    /// The regression this crate's live database would have hit: a
    /// database that ran `migrate()` before `script_count` existed in
    /// `DDL` must still gain the column on its NEXT `migrate()` call, not
    /// silently stay on the old shape — and running `migrate()` a further
    /// time after that must still be a no-op, not an "duplicate column"
    /// error.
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
        migrate(&conn).unwrap();
        assert_eq!(rc_runs_columns(&conn), columns, "a fresh migrate is the DDL");
    }

    /// An old store's `rc_runs.context_type` is renamed `rc_dir`, and an old
    /// row keeps the name the directory had when it ran. The rename runs
    /// before the legacy `CHECK` rebuild, so a store that needs both ends on
    /// `rc_dir` with its rows. A second `migrate` changes nothing.
    ///
    /// Falsified by leaving the old column, by rewriting the value, or by a
    /// rebuild that copies a column the rename has moved.
    #[test]
    fn migrate_renames_rc_runs_context_type_to_rc_dir_keeping_old_values() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE rc_runs (
                run_id       TEXT    NOT NULL PRIMARY KEY,
                context_id   BLOB    NOT NULL,
                context_type TEXT    NOT NULL,
                verb         TEXT    NOT NULL,
                started_at   INTEGER NOT NULL,
                finished_at  INTEGER,
                outcome      TEXT CHECK (outcome IS NULL OR outcome IN ('ok', 'failed'))
            );
            INSERT INTO rc_runs (run_id, context_id, context_type, verb, started_at, outcome)
            VALUES ('r1', X'01', 'director', 'create', 1000, 'ok');",
        )
        .unwrap();

        migrate(&conn).unwrap();

        let columns = rc_runs_columns(&conn);
        assert!(columns.iter().any(|c| c == "rc_dir"), "{columns:?}");
        assert!(!columns.iter().any(|c| c == "context_type"), "{columns:?}");
        let dir: String = conn.query_row("SELECT rc_dir FROM rc_runs WHERE run_id = 'r1'", [], |row| row.get(0)).unwrap();
        assert_eq!(dir, "director", "an old row keeps the directory name it ran under");
        let run = crate::rc_runs::get_run(&conn, "r1").unwrap().expect("the old run reads back");
        assert_eq!((run.rc_dir.as_str(), run.outcome), ("director", Some(crate::types::RcOutcome::Ok)));

        migrate(&conn).unwrap();
        assert_eq!(rc_runs_columns(&conn), columns, "a second migrate changes nothing");
    }

    #[test]
    fn migrate_adds_script_count_to_a_database_created_without_it() {
        let conn = Connection::open_in_memory().unwrap();
        // Hand-build the pre-`script_count` shape rather than calling
        // `migrate()` first — calling it would already create the column,
        // defeating the point of this test.
        conn.execute_batch(
            "CREATE TABLE rc_runs (
                run_id       TEXT    NOT NULL PRIMARY KEY,
                context_id   BLOB    NOT NULL,
                context_type TEXT    NOT NULL,
                verb         TEXT    NOT NULL,
                started_at   INTEGER NOT NULL,
                finished_at  INTEGER,
                outcome      TEXT
            );
            INSERT INTO rc_runs (run_id, context_id, context_type, verb, started_at)
            VALUES ('r1', X'01', 'coder', 'create', 1000);",
        )
        .unwrap();

        migrate(&conn).unwrap();

        let has_column = conn
            .prepare("PRAGMA table_info(rc_runs)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<SqliteResult<Vec<String>>>()
            .unwrap()
            .iter()
            .any(|name| name == "script_count");
        assert!(has_column, "script_count must be added to a pre-existing rc_runs table");

        let script_count: Option<i64> = conn
            .query_row("SELECT script_count FROM rc_runs WHERE run_id = 'r1'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(script_count, None, "a pre-existing row gains the column as NULL, not a guessed value");

        // A second migrate() must not try to add the column again.
        migrate(&conn).unwrap();
    }

    #[test]
    fn migrate_adds_rc_script_settlement_columns_to_an_existing_run_log() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE script_bodies (sha256 TEXT NOT NULL PRIMARY KEY, body TEXT NOT NULL, first_seen_at INTEGER NOT NULL);
             CREATE TABLE rc_runs (
                 run_id TEXT NOT NULL PRIMARY KEY, context_id BLOB NOT NULL, context_type TEXT NOT NULL,
                 verb TEXT NOT NULL, started_at INTEGER NOT NULL, finished_at INTEGER, outcome TEXT, script_count INTEGER
             );
             CREATE TABLE rc_run_scripts (
                 run_id TEXT NOT NULL, seq INTEGER NOT NULL, path TEXT NOT NULL, body_sha256 TEXT NOT NULL,
                 exit_code INTEGER, started_at INTEGER NOT NULL, finished_at INTEGER, PRIMARY KEY (run_id, seq)
             );
             INSERT INTO script_bodies VALUES ('body', 'echo ready', 1);
             INSERT INTO rc_runs VALUES ('run', X'01', 'coder', 'create', 1, NULL, NULL, 1);
             INSERT INTO rc_run_scripts VALUES ('run', 0, 'S00.kai', 'body', NULL, 1, NULL);",
        )
        .unwrap();

        migrate(&conn).unwrap();

        for column in ["result_json", "projected_at", "output_block_id"] {
            let found = conn
                .prepare("PRAGMA table_info(rc_run_scripts)")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<SqliteResult<Vec<_>>>()
                .unwrap()
                .iter()
                .any(|name| name == column);
            assert!(found, "{column} must be added to an existing rc_run_scripts table");
        }
        let retained: Option<String> = conn
            .query_row("SELECT result_json FROM rc_run_scripts WHERE run_id = 'run' AND seq = 0", [], |row| row.get(0))
            .unwrap();
        assert_eq!(retained, None, "an existing script has no invented retained result");
        let pending_index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_rc_run_scripts_pending_projection'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending_index, 1, "the pending-projection index must follow the column upgrade");
    }

    /// A database whose `council_decisions` predates `house_rules_head` gains
    /// the column, as NULL for the rows it holds, and a second `migrate` is a
    /// no-op.
    #[test]
    fn migrate_adds_house_rules_head_to_council_decisions_created_without_it() {
        let conn = Connection::open_in_memory().unwrap();
        let ddl = DDL.replace("    house_rules_head  TEXT,\n", "");
        assert_ne!(ddl, DDL, "the fixture removes house_rules_head from the shipped DDL");
        conn.execute_batch(&ddl).unwrap();
        conn.execute_batch(
            "INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                deadline_ms, outcome, miss_cause, control_text_hits, queue_ms, ms)
             VALUES (X'01', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                'miss', 'down', 0, 0, 0);",
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let head: Option<String> =
            conn.query_row("SELECT house_rules_head FROM council_decisions", [], |row| row.get(0)).unwrap();
        assert_eq!(head, None);
    }

    /// A database created before the index existed gains it on the next
    /// `migrate()`, over the rows it already holds. The submission list's
    /// anti-join probes `council_programs` by `program_decision_id`, which the
    /// primary key's `decision_id` prefix does not cover.
    #[test]
    fn migrate_adds_the_program_decision_index_to_an_existing_database() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        // The shape a database migrated before the index existed keeps: its
        // rows, and no index over them.
        conn.execute_batch("DROP INDEX IF EXISTS idx_council_programs_program_decision").unwrap();
        conn.execute_batch(
            "INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                deadline_ms, outcome, miss_cause, control_text_hits, queue_ms, ms)
             VALUES (X'01', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                'miss', 'down', 0, 0, 0);
             INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                deadline_ms, outcome, miss_cause, control_text_hits, queue_ms, ms)
             VALUES (X'04', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                'allow', NULL, 0, 0, 0);
             INSERT INTO council_programs (decision_id, seq, statement_idx, command, language, unread_cause,
                program_decision_id)
             VALUES (X'01', 0, 0, 'python3 x.py', 'python', NULL, X'04');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let has_index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_council_programs_program_decision'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(has_index, 1, "the program-decision index must follow an existing database");
        let programs: i64 = conn.query_row("SELECT COUNT(*) FROM council_programs", [], |row| row.get(0)).unwrap();
        assert_eq!(programs, 1, "the index build keeps the program rows it covers");
    }

    /// A database whose `council_decisions` predates `seat_bump` gains it,
    /// filled once for the rows it holds: an unlinked bump reads as its
    /// flavor, an unlinked miss as `unjudged`, and a linked row stays
    /// unset. A second `migrate` changes nothing.
    #[test]
    fn migrate_backfills_seat_bump_for_council_decisions_created_without_it() {
        let conn = Connection::open_in_memory().unwrap();
        let ddl = DDL.replace("    seat_bump         TEXT,\n", "");
        assert_ne!(ddl, DDL, "the fixture removes seat_bump from the shipped DDL");
        conn.execute_batch(&ddl).unwrap();
        let row = |id: &str, outcome: &str, cause: &str, flavor: &str| {
            format!(
                "INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                    spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                    deadline_ms, outcome, miss_cause, control_text_hits, queue_ms, ms, bump_flavor)
                 VALUES (X'{id}', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                    '{outcome}', {cause}, 0, 0, 0, {flavor});"
            )
        };
        conn.execute_batch(&row("01", "bump", "NULL", "'try_harder'")).unwrap();
        conn.execute_batch(&row("02", "miss", "'down'", "NULL")).unwrap();
        conn.execute_batch(&row("03", "allow", "NULL", "NULL")).unwrap();
        migrate(&conn).unwrap();
        conn.execute("UPDATE council_decisions SET seat_bump = 'kept' WHERE decision_id = X'03'", []).unwrap();
        migrate(&conn).unwrap();
        let read = |id: u8| -> Option<String> {
            conn.query_row("SELECT seat_bump FROM council_decisions WHERE decision_id = ?1", [vec![id]], |r| r.get(0)).unwrap()
        };
        assert_eq!(read(1).as_deref(), Some("try_harder"));
        assert_eq!(read(2).as_deref(), Some("unjudged"));
        assert_eq!(read(3).as_deref(), Some("kept"), "the second migrate does not fill again");
    }

    /// A database built when a read's rendered-text hash was
    /// `rendered_sha256` keeps it under `rendered_hash`, nagaya-api's name since
    /// that hash became a BLAKE3 content id. A second `migrate` is a no-op.
    #[test]
    fn migrate_renames_rendered_sha256_and_keeps_its_values() {
        let conn = Connection::open_in_memory().unwrap();
        let old = DDL.replace("    rendered_hash   TEXT    NOT NULL,", "    rendered_sha256 TEXT    NOT NULL,");
        assert!(old.contains("rendered_sha256 TEXT"), "the fixture gives the old shape");
        conn.execute_batch(&old).unwrap();
        conn.execute_batch(
            "INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                deadline_ms, outcome, miss_cause, control_text_hits, queue_ms, ms)
             VALUES (X'01', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                'miss', 'down', 0, 0, 0);
             INSERT INTO council_reads (decision_id, read_idx, snapshot, rendered_sha256)
             VALUES (X'01', 0, 'snap', 'sha-old');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let hash: String = conn.query_row("SELECT rendered_hash FROM council_reads", [], |row| row.get(0)).unwrap();
        assert_eq!(hash, "sha-old");
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_table_info('council_reads') WHERE name = 'rendered_sha256'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "council_reads still has rendered_sha256");
    }

    /// A database built when the column was `seat_head` and the observation
    /// columns were `seat_label` and `seat_context_id` keeps its rows under
    /// the new names: `house_rules_head`, `reviewer_label`, `reviewer_context_id`.
    /// A second `migrate` is a no-op.
    ///
    /// Falsified by a migration that only adds the new columns: the old
    /// values read back as NULL, or the old `NOT NULL` column rejects the
    /// insert after the migration.
    #[test]
    fn migrate_renames_the_seat_columns_and_keeps_their_values() {
        let conn = Connection::open_in_memory().unwrap();
        let old = DDL
            .replace("house_rules_head  TEXT", "seat_head         TEXT")
            .replace("reviewer_label  TEXT    NOT NULL", "seat_label      TEXT    NOT NULL")
            .replace("reviewer_context_id BLOB", "seat_context_id BLOB");
        for column in ["    seat_head         TEXT,", "    seat_label      TEXT    NOT NULL,", "    seat_context_id BLOB,"] {
            assert!(old.contains(column), "the fixture gives the old shape `{column}`");
        }
        conn.execute_batch(&old).unwrap();
        conn.execute_batch(
            "INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                deadline_ms, outcome, miss_cause, control_text_hits, queue_ms, ms, seat_head)
             VALUES (X'01', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                'miss', 'down', 0, 0, 0, 'snap:old');
             INSERT INTO council_observations (observation_id, decision_id, seat_label, seat_context_id, spec_name,
                spec_id, server_model, weight_hash, tokenizer_hash, template, engine, outcome, miss_cause,
                queue_ms, ms)
             VALUES (X'0A', X'01', 'council-banto', X'0B', 'direction-check', '', '', '', '', '', '', 'miss',
                'late', 0, 0);",
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let head: Option<String> =
            conn.query_row("SELECT house_rules_head FROM council_decisions", [], |row| row.get(0)).unwrap();
        assert_eq!(head.as_deref(), Some("snap:old"));
        let (label, ctx): (String, Option<Vec<u8>>) = conn
            .query_row("SELECT reviewer_label, reviewer_context_id FROM council_observations", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!((label.as_str(), ctx), ("council-banto", Some(vec![0x0B])));
        for gone in [("council_decisions", "seat_head"), ("council_observations", "seat_label"), ("council_observations", "seat_context_id")] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('{}') WHERE name = '{}'", gone.0, gone.1), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{} still has {}", gone.0, gone.1);
        }
    }

    /// A database built when the observation columns were `voice_label` and
    /// `voice_context_id` and the skip table was `council_voice_skips` keeps
    /// its rows under `reviewer_label`, `reviewer_context_id`, and
    /// `council_reviewer_skips`. A second `migrate` is a no-op.
    ///
    /// Falsified by a migration that only creates the new names: the old rows
    /// stay behind under the old names and the new table reads empty.
    #[test]
    fn migrate_renames_the_voice_names_and_keeps_their_rows() {
        let conn = Connection::open_in_memory().unwrap();
        let old = DDL
            .replace("reviewer_label  TEXT    NOT NULL", "voice_label     TEXT    NOT NULL")
            .replace("reviewer_context_id BLOB", "voice_context_id BLOB")
            .replace("council_reviewer_skips", "council_voice_skips");
        for needle in ["    voice_label     TEXT    NOT NULL,", "    voice_context_id BLOB,", "council_voice_skips ("] {
            assert!(old.contains(needle), "the fixture gives the old shape `{needle}`");
        }
        conn.execute_batch(&old).unwrap();
        conn.execute_batch(
            "INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                deadline_ms, outcome, miss_cause, control_text_hits, queue_ms, ms)
             VALUES (X'01', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                'miss', 'down', 0, 0, 0);
             INSERT INTO council_observations (observation_id, decision_id, voice_label, voice_context_id, spec_name,
                spec_id, server_model, weight_hash, tokenizer_hash, template, engine, outcome, miss_cause,
                queue_ms, ms)
             VALUES (X'0A', X'01', 'council-banto', X'0B', 'direction-check', '', '', '', '', '', '', 'miss',
                'late', 0, 0);
             INSERT INTO council_voice_skips (decision_id, seq, principal_id, character_name)
             VALUES (X'01', 0, X'0C', 'carol');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let (label, ctx): (String, Option<Vec<u8>>) = conn
            .query_row("SELECT reviewer_label, reviewer_context_id FROM council_observations", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!((label.as_str(), ctx), ("council-banto", Some(vec![0x0B])));
        let skipped: String =
            conn.query_row("SELECT character_name FROM council_reviewer_skips", [], |row| row.get(0)).unwrap();
        assert_eq!(skipped, "carol");
        let old_table: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'council_voice_skips'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(old_table, 0);
        for gone in ["voice_label", "voice_context_id"] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('council_observations') WHERE name = '{gone}'"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "council_observations still has {gone}");
        }
    }

    /// A database whose `council_decisions` predates `bump_flavor` gains the
    /// column, as NULL for the rows it holds.
    #[test]
    fn migrate_adds_bump_flavor_to_council_decisions_created_without_it() {
        let conn = Connection::open_in_memory().unwrap();
        let ddl = DDL.replace("    bump_flavor       TEXT,\n", "");
        assert_ne!(ddl, DDL, "the fixture removes bump_flavor from the shipped DDL");
        conn.execute_batch(&ddl).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO council_decisions (decision_id, context_id, principal_id, submission_digest, spec_id,
                spec_name, server_model, weight_hash, tokenizer_hash, template, engine, pool_method, pool_weights,
                deadline_ms, outcome, control_text_hits, queue_ms, ms, bump_flavor)
             VALUES (X'01', X'02', X'03', 'd', 's', 'n', 'm', 'w', 't', 'tp', 'e', 'linear', 'uniform', 700,
                'bump', 0, 0, 0, 'do_less');",
        )
        .unwrap();
    }

    #[test]
    fn migrate_adds_served_model_to_council_evidence_created_without_it() {
        let conn = Connection::open_in_memory().unwrap();
        let ddl = DDL.replace("    reply_hash  TEXT,\n    served_model TEXT\n", "    reply_hash  TEXT\n");
        assert_ne!(ddl, DDL, "the fixture removes served_model from the shipped DDL");
        conn.execute_batch(&ddl).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let has: bool = conn
            .query_row("SELECT COUNT(*) > 0 FROM pragma_table_info('council_evidence') WHERE name = 'served_model'", [], |r| r.get(0))
            .unwrap();
        assert!(has);
    }

    /// The same regression as
    /// `migrate_adds_script_count_to_a_database_created_without_it`, for
    /// `pair_owner`: a database that ran `migrate()` before this column
    /// existed must gain it, as NULL, on its next `migrate()`, and the
    /// column must round-trip a written value afterward.
    #[test]
    fn migrate_adds_pair_owner_to_a_database_created_without_it() {
        let conn = Connection::open_in_memory().unwrap();
        // Hand-build the shape `approvals` had once `cwd`/`exec_source`/
        // `command_block_id`/`output_block_id` already existed but
        // `pair_owner` did not, rather than calling `migrate()` first —
        // calling it would already create the column, defeating the point
        // of this test.
        conn.execute_batch(
            "CREATE TABLE approvals (
                request_id       TEXT    NOT NULL PRIMARY KEY,
                context_id       BLOB    NOT NULL,
                principal_id     BLOB    NOT NULL,
                origin           TEXT    NOT NULL,
                instance         TEXT,
                tool             TEXT,
                hook_id          TEXT,
                description      TEXT    NOT NULL,
                authorized_label TEXT,
                rc_run_id        TEXT,
                status           TEXT    NOT NULL DEFAULT 'pending',
                created_at       INTEGER NOT NULL,
                expires_at       INTEGER,
                claimed_at       INTEGER,
                claimed_by       BLOB,
                decided_at       INTEGER,
                decided_by       BLOB,
                decided_option   TEXT,
                remember_scope   TEXT,
                auto_reason      TEXT,
                cwd              TEXT,
                exec_source      TEXT,
                command_block_id TEXT,
                output_block_id  TEXT
            );
            INSERT INTO approvals (request_id, context_id, principal_id, origin, description, created_at)
            VALUES ('r1', X'01', X'02', 'shell_gate', 'x', 1000);",
        )
        .unwrap();

        migrate(&conn).unwrap();

        let columns = conn
            .prepare("PRAGMA table_info(approvals)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<SqliteResult<Vec<String>>>()
            .unwrap();
        assert!(columns.iter().any(|name| name == "pair_owner"));
        assert!(columns.iter().any(|name| name == "actor_id"));
        assert!(columns.iter().any(|name| name == "reviewer_id"));

        let pair_owner: Option<String> = conn
            .query_row("SELECT pair_owner FROM approvals WHERE request_id = 'r1'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pair_owner, None, "a pre-existing row gains the column as NULL, not a guessed value");

        let identities: (Option<Vec<u8>>, Option<Vec<u8>>) = conn
            .query_row("SELECT actor_id, reviewer_id FROM approvals WHERE request_id = 'r1'", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(identities, (None, None), "legacy rows must not gain guessed actor or reviewer identities");

        conn.execute("UPDATE approvals SET pair_owner = 'turn' WHERE request_id = 'r1'", [])
            .unwrap();
        let round_tripped: String = conn
            .query_row("SELECT pair_owner FROM approvals WHERE request_id = 'r1'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(round_tripped, "turn", "the column must round-trip a written value");

        // A second migrate() must not try to add the column again.
        migrate(&conn).unwrap();
    }

    /// Bring a migrated database back to the shape that shipped before
    /// `redeemed` was an event kind, and seed the `approvals` parent row
    /// the rebuilt table's foreign key needs. Migrating first and putting
    /// the old table back is closer to a real deployed database than
    /// hand-building one table on a bare connection: the FK target and the
    /// generation trigger both exist, exactly as they do in kernel.db.
    fn put_approval_events_back_on_its_legacy_shape(conn: &Connection) {
        migrate(conn).unwrap();
        conn.execute_batch(
            "DROP TABLE approval_events;
             CREATE TABLE approval_events (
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
        .unwrap();
        conn.execute(
            "INSERT INTO approvals (request_id, context_id, principal_id, origin, description)
             VALUES ('r1', X'01', X'02', 'shell_gate', 'x')",
            [],
        )
        .unwrap();
    }

    /// A database carrying the old value-enum `CHECK` on
    /// `approval_events.kind` must lose it on the next `migrate()`, keep
    /// every row it already had, and accept a value the old constraint
    /// rejected. Falsified by reverting `drop_legacy_value_enum_checks` to
    /// `Ok(false)`: the INSERT then failed with "CHECK constraint failed".
    #[test]
    fn migrate_drops_a_legacy_kind_check_and_keeps_the_rows() {
        let conn = Connection::open_in_memory().unwrap();
        put_approval_events_back_on_its_legacy_shape(&conn);
        conn.execute(
            "INSERT INTO approval_events (request_id, seq, kind, note, created_at)
             VALUES ('r1', 0, 'decided', 'kept', 1000)",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_events'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("CHECK"), "the value-enum CHECK must be gone, got: {sql}");

        let (kind, note, created_at): (String, String, i64) = conn
            .query_row(
                "SELECT kind, note, created_at FROM approval_events WHERE request_id = 'r1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((kind.as_str(), note.as_str(), created_at), ("decided", "kept", 1000),
            "the rebuild must carry every column across, timestamps included");

        conn.execute(
            "INSERT INTO approval_events (request_id, seq, kind) VALUES ('r1', 1, 'redeemed')",
            [],
        )
        .expect("a kind the old CHECK rejected must now insert");

        // Still safe to call on every process start.
        migrate(&conn).unwrap();
    }

    /// The rebuild drops `approval_events`, and SQLite drops that table's
    /// triggers with it. `migrate` runs the rebuild before `DDL` so the
    /// trigger comes back; this pins that ordering. Falsified by moving
    /// `drop_legacy_value_enum_checks` after `execute_batch(DDL)`, which
    /// left the generation counter frozen at its starting value.
    #[test]
    fn the_generation_trigger_survives_the_rebuild() {
        let conn = Connection::open_in_memory().unwrap();
        put_approval_events_back_on_its_legacy_shape(&conn);

        migrate(&conn).unwrap();

        let before: i64 = conn
            .query_row("SELECT generation FROM ledger_generation WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO approval_events (request_id, seq, kind) VALUES ('r1', 0, 'redeemed')",
            [],
        )
        .unwrap();
        let after: i64 = conn
            .query_row("SELECT generation FROM ledger_generation WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert!(after > before, "an event insert must still bump the generation counter");
    }

    #[test]
    fn every_table_this_module_claims_actually_exists() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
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
        migrate(&conn).unwrap();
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
        migrate(&conn).unwrap();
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
        migrate(&conn).unwrap();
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

    // ── `drop_legacy_value_enum_checks` coverage ───────────────────────

    /// The pre-rule `CREATE TABLE` text for every table
    /// `VALUE_ENUM_REBUILD_SPECS` rebuilds — what each table looked like
    /// before its value-enum `CHECK` was dropped. Backs both
    /// `put_table_back_on_legacy_shape` and
    /// `rebuilt_table_schema_matches_a_fresh_migration`, which is what
    /// actually pins `DDL` and `VALUE_ENUM_REBUILD_SPECS` together as one
    /// source of truth instead of two that can drift apart.
    const LEGACY_SHAPES: &[(&str, &str)] = &[
        (
            "approval_statements",
            "CREATE TABLE approval_statements (
                statement_digest TEXT    NOT NULL PRIMARY KEY,
                rendered          TEXT    NOT NULL,
                statement_kind    TEXT    NOT NULL,
                has_free_vars     INTEGER NOT NULL CHECK (has_free_vars IN (0, 1)),
                created_at        INTEGER NOT NULL
                    DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
            );",
        ),
        (
            "approval_statement_commands",
            "CREATE TABLE approval_statement_commands (
                statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
                cmd_seq          INTEGER NOT NULL,
                name             TEXT    NOT NULL,
                backgrounded     INTEGER NOT NULL CHECK (backgrounded IN (0, 1)),
                PRIMARY KEY (statement_digest, cmd_seq)
            );",
        ),
        (
            "approval_statement_args",
            "CREATE TABLE approval_statement_args (
                statement_digest TEXT    NOT NULL,
                cmd_seq          INTEGER NOT NULL,
                arg_seq          INTEGER NOT NULL,
                value_kind       TEXT    NOT NULL CHECK (value_kind IN ('plain', 'redacted')),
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
            );",
        ),
        (
            "approval_statement_redirects",
            "CREATE TABLE approval_statement_redirects (
                statement_digest TEXT    NOT NULL,
                cmd_seq          INTEGER NOT NULL,
                redir_seq        INTEGER NOT NULL,
                op               TEXT    NOT NULL,
                value_kind       TEXT    NOT NULL CHECK (value_kind IN ('plain', 'redacted')),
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
            );",
        ),
        (
            "approval_statement_vars",
            "CREATE TABLE approval_statement_vars (
                statement_digest TEXT NOT NULL,
                name             TEXT NOT NULL,
                binding          TEXT NOT NULL CHECK (binding IN ('free', 'bound')),
                PRIMARY KEY (statement_digest, name),
                FOREIGN KEY (statement_digest) REFERENCES approval_statements(statement_digest)
            );",
        ),
        (
            "rc_runs",
            "CREATE TABLE rc_runs (
                run_id       TEXT    NOT NULL PRIMARY KEY,
                context_id   BLOB    NOT NULL,
                context_type TEXT    NOT NULL,
                verb         TEXT    NOT NULL,
                started_at   INTEGER NOT NULL
                    DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
                finished_at  INTEGER,
                outcome      TEXT CHECK (outcome IS NULL OR outcome IN ('ok', 'failed', 'abandoned')),
                script_count INTEGER
            );",
        ),
        (
            "approvals",
            "CREATE TABLE approvals (
                request_id       TEXT    NOT NULL PRIMARY KEY,
                context_id       BLOB    NOT NULL,
                principal_id     BLOB    NOT NULL,
                origin           TEXT    NOT NULL CHECK (origin IN ('hook', 'shell_gate', 'kj_verb')),
                instance         TEXT,
                tool             TEXT,
                hook_id          TEXT,
                description      TEXT    NOT NULL,
                authorized_label TEXT,
                rc_run_id        TEXT    REFERENCES rc_runs(run_id),
                status           TEXT    NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'claimed', 'allowed', 'denied', 'expired', 'abandoned')),
                created_at       INTEGER NOT NULL
                    DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
                expires_at       INTEGER,
                claimed_at       INTEGER,
                claimed_by       BLOB,
                decided_at       INTEGER,
                decided_by       BLOB,
                decided_option   TEXT,
                remember_scope   TEXT,
                auto_reason      TEXT
            );",
        ),
        (
            "approval_signals",
            "CREATE TABLE approval_signals (
                request_id  TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
                seq         INTEGER NOT NULL,
                source_kind TEXT    NOT NULL CHECK (source_kind IN ('rule', 'classifier')),
                source_id   TEXT,
                model_id    TEXT,
                weight_hash TEXT,
                stmt_seq    INTEGER,
                cmd_seq     INTEGER,
                label       TEXT,
                score       REAL,
                verdict     TEXT    NOT NULL CHECK (verdict IN ('escalate', 'deny', 'allow')),
                PRIMARY KEY (request_id, seq)
            );",
        ),
        (
            "approval_events",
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
        ),
        (
            "approval_rules",
            "CREATE TABLE approval_rules (
                rule_id          TEXT    NOT NULL PRIMARY KEY,
                statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
                authorized_label TEXT    NOT NULL,
                context_id       BLOB,
                principal_id     BLOB,
                scope            TEXT    NOT NULL CHECK (scope IN ('session', 'always')),
                allow            INTEGER NOT NULL CHECK (allow IN (0, 1)),
                created_at       INTEGER NOT NULL
                    DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
                created_by       BLOB,
                learned_from     TEXT    REFERENCES approvals(request_id),
                revoked_at       INTEGER
            );",
        ),
    ];

    /// Force `table` back onto its pre-rule `CREATE TABLE` text from
    /// `LEGACY_SHAPES`, on an already-migrated (current-shape) connection.
    /// Dropping one table this way never risks a cascade on its own: FK
    /// enforcement defaults to OFF on a bare `Connection::open_in_memory()`,
    /// and a test that needs it ON (the cascade test below) does the swap
    /// while the table is still empty, before any row is seeded.
    fn put_table_back_on_legacy_shape(conn: &Connection, table: &str) {
        let legacy_sql = LEGACY_SHAPES
            .iter()
            .find(|(name, _)| *name == table)
            .unwrap_or_else(|| panic!("no LEGACY_SHAPES entry for {table}"))
            .1;
        conn.execute_batch(&format!("DROP TABLE {table};\n{legacy_sql}")).unwrap();
    }

    /// Strip what differs between a hand-written `CREATE TABLE` and one
    /// SQLite wrote back after an `ALTER TABLE ... RENAME TO` for reasons
    /// that carry no schema meaning: `--` comments (`DDL`'s column
    /// commentary; a spec's `body` carries none), and the double-quotes
    /// SQLite adds around the renamed identifier
    /// (`CREATE TABLE "approval_statements"`) that `DDL`'s own text never
    /// has. Leaves every column, key, `CHECK`, and `REFERENCES` clause
    /// exactly as significant as it was.
    fn normalize_schema_sql(sql: &str) -> String {
        let mut normalized = String::new();
        for line in sql.lines() {
            let code = line.split("--").next().unwrap_or("").trim();
            if !code.is_empty() {
                normalized.push_str(code);
                normalized.push(' ');
            }
        }
        normalized.replace('"', "")
    }

    /// `VALUE_ENUM_REBUILD_SPECS` and `DDL` are two independent sources of
    /// truth for the same table shapes; this is what catches a future edit
    /// to one that forgets the other. For every rebuilt table, the
    /// (comment- and quoting-normalized) schema text a fresh `migrate()`
    /// produces must equal the schema text produced by rebuilding that
    /// table up from its legacy shape. Falsified by dropping a column from
    /// one spec's `body` without making the matching edit in `DDL`: the
    /// two normalized strings then differ.
    #[test]
    fn rebuilt_table_schema_matches_a_fresh_migration() {
        let fresh = Connection::open_in_memory().unwrap();
        migrate(&fresh).unwrap();

        for spec in VALUE_ENUM_REBUILD_SPECS {
            let fresh_sql: String = fresh
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [spec.table],
                    |row| row.get(0),
                )
                .unwrap();

            let rebuilt_conn = Connection::open_in_memory().unwrap();
            migrate(&rebuilt_conn).unwrap();
            put_table_back_on_legacy_shape(&rebuilt_conn, spec.table);
            migrate(&rebuilt_conn).unwrap();
            let rebuilt_sql: String = rebuilt_conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [spec.table],
                    |row| row.get(0),
                )
                .unwrap();

            assert_eq!(
                normalize_schema_sql(&fresh_sql),
                normalize_schema_sql(&rebuilt_sql),
                "{} rebuilt from its legacy shape must match a fresh migration's shape\nfresh: {fresh_sql}\nrebuilt: {rebuilt_sql}",
                spec.table
            );
        }
    }

    /// The whole point of the `foreign_keys = OFF` window: `approvals` is
    /// the `ON DELETE CASCADE` parent of seven tables, and a naive rebuild
    /// (`DROP TABLE approvals` with FK enforcement left ON) deletes every
    /// one of their rows along with it. This seeds a row in each of the
    /// six, puts `approvals` back on its legacy `CHECK` shape while it is
    /// still empty (so the swap itself cannot cascade anything away),
    /// seeds the parent and child rows, then migrates on a connection with
    /// `foreign_keys = ON` — the kernel's real setting
    /// (`kaijutsu-kernel/src/kernel_db.rs`) — and asserts every child row
    /// survived. Falsified by removing the `foreign_keys = OFF`/restore
    /// bracket from `drop_legacy_value_enum_checks`: every child table
    /// then comes back empty.
    /// A rebuild spec restates a shape `DDL` already holds, so the two can
    /// drift — and a spec that is missing a column does not fail, it
    /// silently rebuilds the table without it and throws that column's data
    /// away.
    ///
    /// This compares a rebuilt table against a freshly-created one, column
    /// for column, which is the only check that catches an omission rather
    /// than a typo. Falsified by deleting `cwd` or `exec_source` from the
    /// `approvals` spec's `body` and `columns`.
    #[test]
    fn a_rebuilt_table_has_the_same_columns_as_a_fresh_one() {
        fn columns_of(conn: &Connection, table: &str) -> Vec<(String, String)> {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            let mut cols: Vec<(String, String)> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            cols.sort();
            cols
        }

        let fresh = Connection::open_in_memory().unwrap();
        migrate(&fresh).unwrap();

        for spec in VALUE_ENUM_REBUILD_SPECS {
            let rebuilt = Connection::open_in_memory().unwrap();
            migrate(&rebuilt).unwrap();
            // Put the legacy shape back so `migrate`'s rebuild fires on it.
            put_table_back_on_legacy_shape(&rebuilt, spec.table);
            migrate(&rebuilt).unwrap();

            assert_eq!(
                columns_of(&rebuilt, spec.table),
                columns_of(&fresh, spec.table),
                "{}'s rebuild spec has drifted from DDL — a rebuild would drop \
                 the columns it does not name",
                spec.table,
            );
        }
    }

    #[test]
    fn rebuilding_approvals_preserves_every_cascading_child() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        migrate(&conn).unwrap();

        // `approvals` is empty at this point, so this swap cannot cascade.
        put_table_back_on_legacy_shape(&conn, "approvals");

        conn.execute(
            "INSERT INTO approvals (request_id, context_id, principal_id, origin, description)
             VALUES ('r1', X'01', X'02', 'shell_gate', 'x')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm x', 'command', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_ask_statements (request_id, stmt_seq, statement_digest)
             VALUES ('r1', 0, 'd1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_options (request_id, seq, option_id, label, kind)
             VALUES ('r1', 0, 'allow', 'Allow', 'allow')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_env (request_id, seq, name, value) VALUES ('r1', 0, 'FOO', 'bar')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_signals (request_id, seq, source_kind, verdict) VALUES ('r1', 0, 'rule', 'allow')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO approval_events (request_id, seq, kind) VALUES ('r1', 0, 'claimed')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO approval_refusals (request_id, seq, reason) VALUES ('r1', 0, 'self_approval')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO approval_redemptions (request_id) VALUES ('r1')", []).unwrap();

        migrate(&conn).unwrap();

        for (table, expected) in [
            ("approval_ask_statements", 1_i64),
            ("approval_options", 1),
            ("approval_env", 1),
            ("approval_signals", 1),
            ("approval_events", 1),
            ("approval_refusals", 1),
            ("approval_redemptions", 1),
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table} WHERE request_id = 'r1'"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, expected, "{table} lost its row to a cascading DROP of approvals");
        }

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approvals'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("CHECK"), "the origin/status value-enum CHECKs must be gone, got: {sql}");

        conn.execute(
            "INSERT INTO approvals (request_id, context_id, principal_id, origin, description, status)
             VALUES ('r2', X'01', X'02', 'a brand new origin', 'x', 'sideways')",
            [],
        )
        .expect("a value the old origin/status CHECKs rejected must now insert");

        let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(foreign_keys, 1, "migrate must restore the caller's foreign_keys setting");

        // `approvals_decided_is_immutable` and the ledger_generation
        // triggers live on `approvals` and are dropped along with it; both
        // must come back via the post-rebuild `DDL` re-run.
        conn.execute("UPDATE approvals SET status = 'denied' WHERE request_id = 'r1'", []).unwrap();
        let err = conn
            .execute("UPDATE approvals SET status = 'allowed' WHERE request_id = 'r1'", [])
            .unwrap_err();
        assert!(err.to_string().contains("guarantee 6"), "the immutability trigger must survive the rebuild");

        let generation: i64 =
            conn.query_row("SELECT generation FROM ledger_generation WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert!(generation > 0, "the generation triggers on approvals must survive the rebuild");
    }

    #[test]
    fn migrate_drops_legacy_check_on_approval_statements_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_statements");
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm x', 'command', 1)",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_statements'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("CHECK"), "the has_free_vars CHECK must be gone, got: {sql}");

        let has_free_vars: i64 = conn
            .query_row(
                "SELECT has_free_vars FROM approval_statements WHERE statement_digest = 'd1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_free_vars, 1, "the rebuild must keep the existing row");

        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d2', 'rm y', 'command', 2)",
            [],
        )
        .expect("a has_free_vars value the old CHECK rejected must now insert");
    }

    #[test]
    fn migrate_drops_legacy_check_on_approval_statement_commands_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm x', 'command', 0)",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_statement_commands");
        conn.execute(
            "INSERT INTO approval_statement_commands (statement_digest, cmd_seq, name, backgrounded)
             VALUES ('d1', 0, 'rm', 1)",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_statement_commands'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("CHECK"), "the backgrounded CHECK must be gone, got: {sql}");

        let name: String = conn
            .query_row(
                "SELECT name FROM approval_statement_commands WHERE statement_digest = 'd1' AND cmd_seq = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(name, "rm", "the rebuild must keep the existing row");

        conn.execute(
            "INSERT INTO approval_statement_commands (statement_digest, cmd_seq, name, backgrounded)
             VALUES ('d1', 1, 'ls', 2)",
            [],
        )
        .expect("a backgrounded value the old CHECK rejected must now insert");
    }

    /// A third `value_kind` is not testable the way a plain enum-CHECK
    /// drop is: the surviving plain/redacted consistency `CHECK` matches
    /// on the literal strings `'plain'`/`'redacted'` in both of its
    /// branches, so any other `value_kind` fails it regardless of whether
    /// the retired enum `CHECK` is still present. This test pins the
    /// rebuild and row preservation; the surviving `CHECK`'s own behavior
    /// is pinned separately by
    /// `approval_statement_args_consistency_check_survives_its_own_rebuild`.
    #[test]
    fn migrate_drops_legacy_value_kind_check_on_approval_statement_args_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm x', 'command', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_statement_commands (statement_digest, cmd_seq, name, backgrounded)
             VALUES ('d1', 0, 'rm', 0)",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_statement_args");
        conn.execute(
            "INSERT INTO approval_statement_args (statement_digest, cmd_seq, arg_seq, value_kind, value_text)
             VALUES ('d1', 0, 0, 'plain', 'x')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_statement_args'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            sql.matches("CHECK").count(),
            1,
            "the value_kind enum CHECK must be gone but the plain/redacted consistency CHECK must survive, got: {sql}"
        );

        let value_text: String = conn
            .query_row(
                "SELECT value_text FROM approval_statement_args
                 WHERE statement_digest = 'd1' AND cmd_seq = 0 AND arg_seq = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(value_text, "x", "the rebuild must keep the existing row");
    }

    #[test]
    fn migrate_drops_legacy_value_kind_check_on_approval_statement_redirects_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm x', 'command', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_statement_commands (statement_digest, cmd_seq, name, backgrounded)
             VALUES ('d1', 0, 'rm', 0)",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_statement_redirects");
        conn.execute(
            "INSERT INTO approval_statement_redirects
                 (statement_digest, cmd_seq, redir_seq, op, value_kind, value_text)
             VALUES ('d1', 0, 0, '>', 'plain', 'out.txt')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_statement_redirects'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            sql.matches("CHECK").count(),
            1,
            "the value_kind enum CHECK must be gone but the plain/redacted consistency CHECK must survive, got: {sql}"
        );

        let op: String = conn
            .query_row(
                "SELECT op FROM approval_statement_redirects
                 WHERE statement_digest = 'd1' AND cmd_seq = 0 AND redir_seq = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(op, ">", "the rebuild must keep the existing row");
    }

    #[test]
    fn migrate_drops_legacy_check_on_approval_statement_vars_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm ${TARGET}', 'command', 1)",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_statement_vars");
        conn.execute(
            "INSERT INTO approval_statement_vars (statement_digest, name, binding) VALUES ('d1', 'TARGET', 'free')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_statement_vars'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("CHECK"), "the binding CHECK must be gone, got: {sql}");

        let binding: String = conn
            .query_row(
                "SELECT binding FROM approval_statement_vars WHERE statement_digest = 'd1' AND name = 'TARGET'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(binding, "free", "the rebuild must keep the existing row");

        conn.execute(
            "INSERT INTO approval_statement_vars (statement_digest, name, binding)
             VALUES ('d1', 'OTHER', 'sideways')",
            [],
        )
        .expect("a binding value the old CHECK rejected must now insert");
    }

    #[test]
    fn migrate_drops_legacy_check_on_rc_runs_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        put_table_back_on_legacy_shape(&conn, "rc_runs");
        conn.execute(
            "INSERT INTO rc_runs (run_id, context_id, context_type, verb, started_at, outcome)
             VALUES ('run1', X'01', 'coder', 'create', 1000, 'ok')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'rc_runs'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(!sql.contains("CHECK"), "the outcome CHECK must be gone, got: {sql}");

        let outcome: String =
            conn.query_row("SELECT outcome FROM rc_runs WHERE run_id = 'run1'", [], |r| r.get(0)).unwrap();
        assert_eq!(outcome, "ok", "the rebuild must keep the existing row");

        conn.execute(
            "INSERT INTO rc_runs (run_id, context_id, rc_dir, verb, started_at, outcome)
             VALUES ('run2', X'01', 'coder', 'create', 2000, 'sideways')",
            [],
        )
        .expect("an outcome value the old CHECK rejected must now insert");

        let has_index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_rc_runs_context_started'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_index, 1, "idx_rc_runs_context_started must survive the rebuild");
    }

    #[test]
    fn migrate_drops_legacy_checks_on_approval_signals_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approvals (request_id, context_id, principal_id, origin, description)
             VALUES ('r1', X'01', X'02', 'shell_gate', 'x')",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_signals");
        conn.execute(
            "INSERT INTO approval_signals (request_id, seq, source_kind, verdict) VALUES ('r1', 0, 'rule', 'allow')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_signals'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("CHECK"), "the source_kind/verdict CHECKs must be gone, got: {sql}");

        let verdict: String = conn
            .query_row("SELECT verdict FROM approval_signals WHERE request_id = 'r1' AND seq = 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(verdict, "allow", "the rebuild must keep the existing row");

        conn.execute(
            "INSERT INTO approval_signals (request_id, seq, source_kind, verdict)
             VALUES ('r1', 1, 'oracle', 'reconsider')",
            [],
        )
        .expect("a source_kind/verdict value the old CHECKs rejected must now insert");

        let generation_before: i64 =
            conn.query_row("SELECT generation FROM ledger_generation WHERE id = 1", [], |r| r.get(0)).unwrap();
        conn.execute(
            "INSERT INTO approval_signals (request_id, seq, source_kind, verdict) VALUES ('r1', 2, 'rule', 'deny')",
            [],
        )
        .unwrap();
        let generation_after: i64 =
            conn.query_row("SELECT generation FROM ledger_generation WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert!(
            generation_after > generation_before,
            "ledger_generation_bump_on_signal_insert must survive the rebuild"
        );
    }

    /// A database created before `council` was a signal source carries
    /// `CHECK (source_kind IN ('rule', 'classifier'))`. Its signals survive
    /// the migration and a council signal inserts afterward.
    #[test]
    fn a_pre_council_database_keeps_its_signals_and_accepts_a_council_signal() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approvals (request_id, context_id, principal_id, origin, description)
             VALUES ('r1', X'01', X'02', 'shell_gate', 'x')",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_signals");
        conn.execute(
            "INSERT INTO approval_signals (request_id, seq, source_kind, source_id, score, verdict)
             VALUES ('r1', 0, 'rule', 'rule-7', NULL, 'allow'), ('r1', 1, 'classifier', 'risk-v1', 0.25, 'escalate')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO approval_signals (request_id, seq, source_kind, verdict) VALUES ('r1', 2, 'council', 'allow')",
                [],
            )
            .is_err(),
            "the legacy shape must reject the new kind, or this test proves nothing"
        );

        migrate(&conn).unwrap();
        migrate(&conn).unwrap();

        crate::ask::add_signal(
            &conn,
            "r1",
            &crate::types::NewSignal {
                source_kind: crate::types::SignalSourceKind::Council,
                source_id: Some("shell-v1".into()),
                model_id: Some("lfm2d".into()),
                weight_hash: Some("w1".into()),
                stmt_seq: None,
                cmd_seq: None,
                label: Some("allow".into()),
                score: Some(0.93),
                verdict: crate::types::SignalVerdict::Allow,
            },
        )
        .unwrap();

        let signals = crate::ask::list_signals(&conn, "r1").unwrap();
        let kinds: Vec<_> = signals.iter().map(|s| (s.source_kind.as_str(), s.source_id.clone(), s.score)).collect();
        assert_eq!(
            kinds,
            [
                ("rule", Some("rule-7".to_string()), None),
                ("classifier", Some("risk-v1".to_string()), Some(0.25)),
                ("council", Some("shell-v1".to_string()), Some(0.93)),
            ]
        );
    }

    #[test]
    fn migrate_drops_legacy_checks_on_approval_rules_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm ${TARGET}', 'command', 1)",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_rules");
        conn.execute(
            "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, scope, allow)
             VALUES ('rule1', 'd1', 'rm target', 'always', 0)",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();

        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'approval_rules'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("CHECK"), "the scope/allow CHECKs must be gone, got: {sql}");

        let scope: String =
            conn.query_row("SELECT scope FROM approval_rules WHERE rule_id = 'rule1'", [], |r| r.get(0)).unwrap();
        assert_eq!(scope, "always", "the rebuild must keep the existing row");

        conn.execute(
            "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, scope, allow)
             VALUES ('rule2', 'd1', 'rm target', 'forever', 0)",
            [],
        )
        .expect("a scope/allow value the old CHECKs rejected must now insert");

        let has_index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_approval_rules_active'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_index, 1, "idx_approval_rules_active must survive the rebuild");

        let err = conn
            .execute(
                "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, scope, allow)
                 VALUES ('rule3', 'd1', 'rm target', 'always', 1)",
                [],
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("guarantee 3"),
            "approval_rules_reject_free_variable_allow_rules must survive the rebuild"
        );

        let generation_before: i64 =
            conn.query_row("SELECT generation FROM ledger_generation WHERE id = 1", [], |r| r.get(0)).unwrap();
        conn.execute(
            "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, scope, allow)
             VALUES ('rule4', 'd1', 'rm target', 'session', 0)",
            [],
        )
        .unwrap();
        let generation_after: i64 =
            conn.query_row("SELECT generation FROM ledger_generation WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert!(generation_after > generation_before, "ledger_generation_bump_on_rule_insert must survive the rebuild");
    }

    /// The plain/redacted consistency `CHECK` on `approval_statement_args`
    /// is not a value-enum CHECK and must survive its own table's rebuild
    /// untouched — a `plain` row with no `value_text` is an inconsistent
    /// half-state regardless of whether the retired `value_kind` enum
    /// `CHECK` is still there.
    #[test]
    fn approval_statement_args_consistency_check_survives_its_own_rebuild() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm x', 'command', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_statement_commands (statement_digest, cmd_seq, name, backgrounded)
             VALUES ('d1', 0, 'rm', 0)",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_statement_args");
        migrate(&conn).unwrap();

        let err = conn
            .execute(
                "INSERT INTO approval_statement_args (statement_digest, cmd_seq, arg_seq, value_kind, value_text)
                 VALUES ('d1', 0, 0, 'plain', NULL)",
                [],
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("CHECK"),
            "the plain/redacted consistency CHECK must still reject a half-state row, got: {err}"
        );
    }

    /// A second call must not rebuild a table again once its legacy
    /// `CHECK` is gone — asserted directly on `drop_legacy_value_enum_checks`'s
    /// own return value rather than on the rebuilt schema staying
    /// unchanged (a rebuild is deterministic, so a redundant one would
    /// produce identical text and a text comparison would never catch it).
    /// Targets `approval_statement_args` specifically: it keeps a SECOND,
    /// surviving `CHECK` (the plain/redacted consistency check) after its
    /// own rebuild, which is exactly the case a guard on the bare word
    /// `"CHECK"` — instead of `spec.legacy_check`'s exact text — would get
    /// wrong, re-triggering the rebuild forever.
    #[test]
    fn drop_legacy_value_enum_checks_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES ('d1', 'rm x', 'command', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_statement_commands (statement_digest, cmd_seq, name, backgrounded)
             VALUES ('d1', 0, 'rm', 0)",
            [],
        )
        .unwrap();
        put_table_back_on_legacy_shape(&conn, "approval_statement_args");
        conn.execute(
            "INSERT INTO approval_statement_args (statement_digest, cmd_seq, arg_seq, value_kind, value_text)
             VALUES ('d1', 0, 0, 'plain', 'x')",
            [],
        )
        .unwrap();

        let rebuilt_first = drop_legacy_value_enum_checks(&conn).unwrap();
        assert!(rebuilt_first, "the legacy value_kind CHECK must trigger a rebuild the first time");

        let rebuilt_second = drop_legacy_value_enum_checks(&conn).unwrap();
        assert!(
            !rebuilt_second,
            "a second call must not re-rebuild a table that still carries a DIFFERENT, \
             surviving CHECK — this is exactly what a guard on the bare word \"CHECK\" would get wrong"
        );
    }
}
