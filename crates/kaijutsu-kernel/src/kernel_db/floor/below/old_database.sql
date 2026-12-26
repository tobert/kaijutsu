-- The schema of 25e7cde83, before the migrations after it ran.
BEGIN TRANSACTION;
CREATE TABLE approval_ask_statements (
    request_id       TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    stmt_seq         INTEGER NOT NULL,
    statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
    PRIMARY KEY (request_id, stmt_seq)
);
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
);
CREATE TABLE approval_options (
    request_id TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    option_id  TEXT    NOT NULL,
    label      TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    PRIMARY KEY (request_id, seq)
);
CREATE TABLE approval_rules (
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
);
CREATE TABLE approval_signals (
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
);
CREATE TABLE approval_statement_args (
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
);
CREATE TABLE approval_statement_commands (
    statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
    cmd_seq          INTEGER NOT NULL,
    name             TEXT    NOT NULL,
    backgrounded     INTEGER NOT NULL CHECK (backgrounded IN (0, 1)),
    PRIMARY KEY (statement_digest, cmd_seq)
);
CREATE TABLE approval_statement_redirects (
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
);
CREATE TABLE approval_statement_vars (
    statement_digest TEXT NOT NULL,
    name             TEXT NOT NULL,
    binding          TEXT NOT NULL CHECK (binding IN ('free', 'bound')),
    PRIMARY KEY (statement_digest, name),
    FOREIGN KEY (statement_digest) REFERENCES approval_statements(statement_digest)
);
CREATE TABLE approval_statements (
    statement_digest TEXT    NOT NULL PRIMARY KEY,
    rendered          TEXT    NOT NULL,
    -- kaish's open vocabulary ("command", "pipeline", "for", "and_chain",
    -- …) — never CHECK-constrained here because kaish, not this crate,
    -- owns that list and adds to it.
    statement_kind    TEXT    NOT NULL,
    -- Cached at first insert from this statement's own
    -- `approval_statement_vars` rows: 1 iff it has a `binding = 'free'`
    -- variable. This is guarantee 3's fast path — the
    -- `approval_rules_reject_free_variable_allow_rules` trigger below
    -- reads this one column instead of re-scanning
    -- `approval_statement_vars` on every allow-rule insert. Never
    -- recomputed after insert: the statement is immutable, so the answer
    -- can't change under it.
    has_free_vars     INTEGER NOT NULL CHECK (has_free_vars IN (0, 1)),
    created_at        INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE approvals (
    request_id       TEXT    NOT NULL PRIMARY KEY,
    context_id       BLOB    NOT NULL,
    principal_id     BLOB    NOT NULL,
    origin           TEXT    NOT NULL CHECK (origin IN ('hook', 'shell_gate', 'kj_verb')),
    instance         TEXT,
    tool             TEXT,
    hook_id          TEXT,
    description      TEXT    NOT NULL,
    -- The label-not-id anchor (guarantee 4): what this ask NAMED, not an id
    -- that could later resolve elsewhere. NULL is legal here (not every
    -- ask names a single reusable thing) but NOT NULL on `approval_rules`
    -- below — a rule with nothing to compare a redemption's label against
    -- would be a guard that can never fail, which is worse than no rule.
    authorized_label TEXT,
    rc_run_id        TEXT    REFERENCES rc_runs(run_id),
    status           TEXT    NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'claimed', 'allowed', 'denied', 'expired', 'abandoned')),
    created_at       INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    -- Nullable on purpose: whether (and how long until) an ask auto-expires
    -- is caller policy, not something this storage crate should force —
    -- but a NULL here means nothing ever fails this ask closed on a clock,
    -- so a caller that wants guarantee 2's timeout leg must set it, or own
    -- calling `abandon()` some other way.
    expires_at       INTEGER,
    claimed_at       INTEGER,
    claimed_by       BLOB,
    decided_at       INTEGER,
    decided_by       BLOB,
    decided_option   TEXT,
    remember_scope   TEXT,
    auto_reason      TEXT
);
CREATE TABLE attachments (
    track_id              TEXT    NOT NULL REFERENCES tracks(track_id) ON DELETE CASCADE,
    context_id            BLOB    NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    wakeup_every          INTEGER NOT NULL,        -- beat divisor: wake this context every N beats
    rotate_every_phrases  INTEGER,                 -- NULL = never auto-rotate
    ooda_armed            INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (track_id, context_id)
);
CREATE TABLE backend_models (
    backend_id     BLOB NOT NULL REFERENCES backends(backend_id) ON DELETE CASCADE,
    model_id       TEXT NOT NULL,
    context_window INTEGER CHECK (context_window IS NULL OR context_window > 0),
    extra          TEXT,
    PRIMARY KEY (backend_id, model_id)
);
CREATE TABLE backends (
    backend_id           BLOB NOT NULL PRIMARY KEY,
    name                 TEXT NOT NULL UNIQUE,
    kind                 TEXT NOT NULL
        CHECK (kind IN ('anthropic', 'deepseek', 'openai', 'codex-app', 'mock')),
    base_url             TEXT,
    api_key_env          TEXT,
    api_key_file         TEXT,
    key_optional         INTEGER NOT NULL DEFAULT 0,
    request_timeout_secs INTEGER CHECK (request_timeout_secs IS NULL OR request_timeout_secs > 0),
    created_at           INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by           BLOB NOT NULL
);
CREATE TABLE cache_breakpoints (
    context_id   BLOB    NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    seq          INTEGER NOT NULL,
    target_kind  TEXT    NOT NULL,
    target_index INTEGER,
    ttl          TEXT    NOT NULL,
    created_at   INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (context_id, seq)
);
CREATE TABLE cast_slots (
    cast_id         BLOB NOT NULL REFERENCES casts(cast_id) ON DELETE CASCADE,
    role            TEXT NOT NULL,
    backend_id      BLOB NOT NULL REFERENCES backends(backend_id),
    model           TEXT NOT NULL CHECK (model != ''),
    max_tokens      INTEGER CHECK (max_tokens IS NULL OR max_tokens > 0),
    temperature     REAL    CHECK (temperature IS NULL OR (temperature >= 0.0 AND temperature <= 2.0)),
    top_p           REAL    CHECK (top_p IS NULL OR (top_p > 0.0 AND top_p <= 1.0)),
    effort          TEXT,
    thinking_budget INTEGER CHECK (thinking_budget IS NULL OR thinking_budget > 0),
    thinking_style  TEXT,
    loadout         TEXT,
    extra           TEXT,
    PRIMARY KEY (cast_id, role)
);
CREATE TABLE casts (
    cast_id     BLOB NOT NULL PRIMARY KEY,
    label       TEXT NOT NULL UNIQUE COLLATE NOCASE,
    description TEXT,
    created_at  INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by  BLOB NOT NULL
);
CREATE TABLE client_views (
    client_id   TEXT    NOT NULL PRIMARY KEY,
    context_id  BLOB    NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE TABLE context_binding_authorities (
    context_id BLOB NOT NULL REFERENCES context_bindings(context_id) ON DELETE CASCADE,
    authority  TEXT NOT NULL,
    PRIMARY KEY (context_id, authority)
);
CREATE TABLE context_binding_facades (
    context_id BLOB    NOT NULL REFERENCES context_bindings(context_id) ON DELETE CASCADE,
    facade_id  TEXT    NOT NULL,
    order_idx  INTEGER NOT NULL,
    PRIMARY KEY (context_id, facade_id)
);
CREATE TABLE context_binding_instances (
    context_id  BLOB    NOT NULL REFERENCES context_bindings(context_id) ON DELETE CASCADE,
    instance_id TEXT    NOT NULL,
    order_idx   INTEGER NOT NULL,
    PRIMARY KEY (context_id, instance_id)
);
CREATE TABLE context_binding_names (
    context_id    BLOB NOT NULL REFERENCES context_bindings(context_id) ON DELETE CASCADE,
    visible_name  TEXT NOT NULL,
    instance_id   TEXT NOT NULL,
    original_tool TEXT NOT NULL,
    PRIMARY KEY (context_id, visible_name)
);
CREATE TABLE context_binding_tools (
    context_id    BLOB    NOT NULL REFERENCES context_bindings(context_id) ON DELETE CASCADE,
    instance_id   TEXT    NOT NULL,
    original_tool TEXT    NOT NULL,
    order_idx     INTEGER NOT NULL,
    PRIMARY KEY (context_id, instance_id, original_tool)
);
CREATE TABLE context_bindings (
    context_id    BLOB    NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    all_instances INTEGER NOT NULL DEFAULT 0,  -- "*"        — every broker instance
    all_facades   INTEGER NOT NULL DEFAULT 0,  -- "facade:*" — every facade surface
    binding_admin INTEGER NOT NULL DEFAULT 0,  -- "admin"    — may write any context's loadout
    binding_rc_write INTEGER NOT NULL DEFAULT 0, -- "rc-write" — may write /etc/rc via file tools
    updated_at    INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE context_edges (
    edge_id    BLOB NOT NULL PRIMARY KEY,
    source_id  BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    target_id  BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    kind       TEXT NOT NULL DEFAULT 'structural',
    metadata   TEXT,
    created_at INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE context_env (
    context_id BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL,
    PRIMARY KEY (context_id, key)
);
CREATE TABLE context_hydration (
    context_id  BLOB    NOT NULL PRIMARY KEY
        REFERENCES contexts(context_id) ON DELETE CASCADE,
    marker      TEXT    NOT NULL,
    window_size INTEGER NOT NULL
);
CREATE TABLE context_shell (
    context_id  BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    cwd         TEXT,
    updated_at  INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE context_usage (
    context_id         BLOB    NOT NULL PRIMARY KEY
        REFERENCES contexts(context_id) ON DELETE CASCADE,
    provider           TEXT    NOT NULL,
    model              TEXT    NOT NULL,
    input_tokens       INTEGER NOT NULL,
    output_tokens      INTEGER NOT NULL,
    cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens   INTEGER NOT NULL DEFAULT 0,
    updated_at         INTEGER NOT NULL
);
CREATE TABLE contexts (
    context_id   BLOB NOT NULL PRIMARY KEY
        REFERENCES documents(document_id) ON DELETE CASCADE,
    label        TEXT,
    provider     TEXT,
    model        TEXT,
    system_prompt TEXT,
    consent_mode TEXT NOT NULL DEFAULT 'collaborative',
    context_state TEXT NOT NULL DEFAULT 'live',
    context_type TEXT NOT NULL DEFAULT 'default',
    created_at   INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by   BLOB NOT NULL,
    forked_from  BLOB REFERENCES contexts(context_id) ON DELETE SET NULL,
    fork_kind    TEXT,
    archived_at  INTEGER,
    concluded_at INTEGER,
    workspace_id BLOB REFERENCES workspaces(workspace_id) ON DELETE SET NULL,
    preset_id    BLOB REFERENCES presets(preset_id) ON DELETE SET NULL,
    last_activity_at INTEGER,
    promoted_at  INTEGER,
    demoted_at   INTEGER,
    paused_at    INTEGER,
    -- The cast this context plays under (NULL = no ensemble assigned, falls
    -- through to the registry default). Distinct from `provider`/`model`
    -- above, which are an explicit per-context override that always wins.
    cast_id      BLOB REFERENCES casts(cast_id) ON DELETE SET NULL,
    -- Advisory hostname the registering client self-reported at creation
    -- (NULL = unknown). See `ContextRow::origin_host`'s doc comment.
    origin_host  TEXT
);
CREATE TABLE doc_snapshots (
    document_id BLOB    NOT NULL PRIMARY KEY,
    seq         INTEGER NOT NULL,
    version     INTEGER NOT NULL,
    state       BLOB    NOT NULL,
    content     TEXT    NOT NULL,
    created_at  INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    FOREIGN KEY (document_id) REFERENCES documents(document_id) ON DELETE CASCADE
);
CREATE TABLE documents (
    document_id  BLOB NOT NULL PRIMARY KEY,
    workspace_id BLOB NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    doc_kind     TEXT NOT NULL DEFAULT 'conversation',
    language     TEXT,
    path         TEXT,
    created_at   INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by   BLOB NOT NULL
);
CREATE TABLE embedding_config (
    id         INTEGER NOT NULL PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    enabled    INTEGER NOT NULL DEFAULT 1,
    model_dir  TEXT    NOT NULL,
    dimensions INTEGER NOT NULL CHECK (dimensions > 0),
    max_tokens INTEGER NOT NULL CHECK (max_tokens > 0)
);
CREATE TABLE hook_scripts (
    script_id   TEXT    NOT NULL PRIMARY KEY,
    body        TEXT    NOT NULL,
    description TEXT,
    created_at  INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by  BLOB    NOT NULL,
    updated_at  INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE hooks (
    hook_id                  TEXT    NOT NULL PRIMARY KEY,
    phase                    TEXT    NOT NULL,
    priority                 INTEGER NOT NULL,
    insertion_idx            INTEGER NOT NULL,
    match_instance           TEXT,
    match_tool               TEXT,
    match_context            BLOB,
    match_principal          TEXT,
    action_kind              TEXT    NOT NULL,
    action_builtin_name      TEXT,
    -- The kaish body that fires at hook evaluation. ALWAYS set for
    -- `action_kind = 'kaish_invoke'` rows: even script-backed hooks
    -- snapshot the body here at install time
    -- (`feedback_script_snapshot_on_instantiation`).
    action_kaish_body        TEXT,
    -- Provenance: if the hook was installed from a shared script in
    -- `hook_scripts`, this records the originating `script_id`. Read
    -- by admin tooling for traceability; NOT re-resolved at hydrate.
    -- Edits to the source script don't leak into existing hooks.
    action_kaish_script_id   TEXT,
    action_result_text       TEXT,
    action_is_error          INTEGER,
    action_deny_reason       TEXT,
    action_log_target        TEXT,
    action_log_level         TEXT,
    -- `action_kind = 'ask'` (D-57): optional description override for the
    -- permission ask. NULL means "auto-generate `{instance}.{tool}` at
    -- fire time" — see `HookAction::Ask` / `AskSpec`.
    action_ask_description   TEXT,
    updated_at               INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    UNIQUE (phase, insertion_idx)
);
CREATE TABLE input_doc_snapshots (
    document_id BLOB    NOT NULL PRIMARY KEY,
    seq         INTEGER NOT NULL,
    state       BLOB    NOT NULL,
    content     TEXT    NOT NULL,
    created_at  INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    FOREIGN KEY (document_id) REFERENCES documents(document_id) ON DELETE CASCADE
);
CREATE TABLE input_oplog (
    document_id BLOB    NOT NULL,
    seq         INTEGER NOT NULL,
    payload     BLOB    NOT NULL,
    created_at  INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (document_id, seq),
    FOREIGN KEY (document_id) REFERENCES documents(document_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE kernel (
    singleton  INTEGER NOT NULL PRIMARY KEY DEFAULT 1
        CHECK (singleton = 1),
    id         BLOB    NOT NULL UNIQUE,
    founder    BLOB    NOT NULL,
    label      TEXT,
    created_at INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE llm_defaults (
    id               INTEGER NOT NULL PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    default_backend  TEXT    NOT NULL,
    default_model    TEXT    NOT NULL CHECK (default_model != ''),
    max_tokens       INTEGER CHECK (max_tokens IS NULL OR max_tokens > 0),
    temperature      REAL    CHECK (temperature IS NULL OR (temperature >= 0.0 AND temperature <= 2.0)),
    top_p            REAL    CHECK (top_p IS NULL OR (top_p > 0.0 AND top_p <= 1.0)),
    effort           TEXT,
    thinking_budget  INTEGER CHECK (thinking_budget IS NULL OR thinking_budget > 0),
    thinking_style   TEXT
);
CREATE TABLE model_aliases (
    alias      TEXT NOT NULL PRIMARY KEY COLLATE NOCASE,
    backend_id BLOB NOT NULL REFERENCES backends(backend_id),
    model      TEXT NOT NULL CHECK (model != '')
);
CREATE TABLE oplog (
    document_id BLOB    NOT NULL,
    seq         INTEGER NOT NULL,
    payload     BLOB    NOT NULL,
    created_at  INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (document_id, seq),
    FOREIGN KEY (document_id) REFERENCES documents(document_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE preset_args (
    preset_id  BLOB NOT NULL REFERENCES presets(preset_id) ON DELETE CASCADE,
    verb       TEXT NOT NULL,
    arg_name   TEXT NOT NULL,
    arg_value  TEXT NOT NULL,
    PRIMARY KEY (preset_id, verb, arg_name, arg_value)
);
CREATE TABLE presets (
    preset_id    BLOB NOT NULL PRIMARY KEY,
    label        TEXT NOT NULL UNIQUE,
    description  TEXT,
    cast_id      BLOB REFERENCES casts(cast_id) ON DELETE SET NULL,
    system_prompt TEXT,
    consent_mode TEXT NOT NULL DEFAULT 'collaborative',
    created_at   INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by   BLOB NOT NULL
);
CREATE TABLE rc_run_scripts (
    run_id      TEXT    NOT NULL REFERENCES rc_runs(run_id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    path        TEXT    NOT NULL,
    body_sha256 TEXT    NOT NULL REFERENCES script_bodies(sha256),
    exit_code   INTEGER,
    started_at  INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    finished_at INTEGER,
    PRIMARY KEY (run_id, seq)
);
CREATE TABLE rc_runs (
    run_id       TEXT    NOT NULL PRIMARY KEY,
    context_id   BLOB    NOT NULL,
    context_type TEXT    NOT NULL,
    verb         TEXT    NOT NULL,
    started_at   INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    finished_at  INTEGER,
    outcome      TEXT CHECK (outcome IS NULL OR outcome IN ('ok', 'failed', 'abandoned'))
);
CREATE TABLE roster_activity (
    source          TEXT    NOT NULL,
    source_local_id TEXT    NOT NULL,
    live            INTEGER NOT NULL CHECK (live IN (0, 1)),
    -- The reporting source's own clock — provenance/display ONLY. Never
    -- compared against `unixepoch()` or another row's `recorded_at` for
    -- staleness (see file header: clock skew across three machines).
    observed_at     INTEGER,
    -- This kernel's wall clock at write time — the ONLY clock recency and
    -- staleness evaluation may use.
    recorded_at     INTEGER NOT NULL,
    PRIMARY KEY (source, source_local_id),
    FOREIGN KEY (source, source_local_id)
        REFERENCES roster_presence(source, source_local_id) ON DELETE CASCADE
);
CREATE TABLE roster_entity (
    -- Principal for humans, context for agents — never a third kind in v1.
    entity_kind   TEXT NOT NULL CHECK (entity_kind IN ('principal', 'context')),
    entity_id     BLOB NOT NULL,
    -- Display label only (a principal's nick, a context's label at the time
    -- it was last seen) — never the join key. The join key is always
    -- (entity_kind, entity_id), which downstream tables reference by FK.
    label         TEXT,
    first_seen_at INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (entity_kind, entity_id)
);
CREATE TABLE roster_presence (
    source          TEXT NOT NULL,
    source_local_id TEXT NOT NULL,
    entity_kind     TEXT NOT NULL,
    entity_id       BLOB NOT NULL,
    -- How liveness is known for this row (design table, three kinds; a
    -- fourth — `heard` — has no v1 producer and is deliberately not built).
    liveness_kind   TEXT NOT NULL CHECK (liveness_kind IN ('bound', 'recent', 'attested')),
    host            TEXT,
    pid             INTEGER,
    proc_start      INTEGER,
    first_seen_at   INTEGER NOT NULL,
    PRIMARY KEY (source, source_local_id),
    FOREIGN KEY (entity_kind, entity_id)
        REFERENCES roster_entity(entity_kind, entity_id) ON DELETE CASCADE
);
CREATE TABLE roster_status (
    entity_kind  TEXT NOT NULL,
    entity_id    BLOB NOT NULL,
    status_text  TEXT,
    -- Exactly four states. `locked`/`screensaver` both map to `away` before
    -- they ever reach this column — the client reports the STATE, never the
    -- mechanism, so no platform vocabulary (logind, DBus, CoreGraphics)
    -- reaches the schema.
    availability TEXT NOT NULL CHECK (availability IN ('active', 'idle', 'away', 'dnd')),
    observed_at  INTEGER,
    recorded_at  INTEGER NOT NULL,
    PRIMARY KEY (entity_kind, entity_id),
    FOREIGN KEY (entity_kind, entity_id)
        REFERENCES roster_entity(entity_kind, entity_id) ON DELETE CASCADE
);
CREATE TABLE script_bodies (
    sha256       TEXT    NOT NULL PRIMARY KEY,
    body         TEXT    NOT NULL,
    first_seen_at INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE tracks (
    track_id          TEXT    NOT NULL PRIMARY KEY,
    period_ms         INTEGER NOT NULL,
    beats_per_phrase  INTEGER NOT NULL,
    playhead_tick     INTEGER,           -- NULL until first beat; else max committed tick
    playing           INTEGER NOT NULL DEFAULT 0,  -- 1=Playing, 0=Stopped
    -- The non-producer context whose document holds the track's materialized
    -- score. Set once at creation; never rewritten. NULL on a pre-score row.
    score_context_id  BLOB,
    -- The clock-source discriminator (ClockSourceKind::kind_str). MUTABLE over a
    -- track's life (docs/tracks.md Stage 3): a track sketched on the system clock
    -- can later be slaved to a MIDI master — unlike set-once `score_context_id`,
    -- the clock *source* is circumstantial. `'system'` is the only kind M1 builds.
    clock_kind        TEXT    NOT NULL DEFAULT 'system',
    -- Rename-aside tombstone (`kj transport delete`, docs/tracks.md Transport).
    -- NULL = live. Set together with the `track_id` rename to `{id}~tombstone-
    -- {deleted_at}` in `tombstone_track`'s transaction, so the two always agree.
    -- `~` is outside the track-id charset (`[a-z0-9_-]`, `kaijutsu_types::track`),
    -- enforced on the attach path via `TrackId::new`, so a tombstoned row can
    -- never collide with — or be re-attached under — a live name. The score
    -- context is untouched: it's the durable recovery payload. Recovery is
    -- sqlite-only by decision: `UPDATE tracks SET track_id = '<original>',
    -- deleted_at = NULL WHERE track_id = '<original>~tombstone-<deleted_at>'`.
    deleted_at        INTEGER
);
CREATE TABLE workspace_paths (
    workspace_id BLOB NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    path         TEXT NOT NULL,
    read_only    INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (workspace_id, path)
);
CREATE TABLE workspaces (
    workspace_id BLOB NOT NULL PRIMARY KEY,
    label        TEXT NOT NULL UNIQUE,
    description  TEXT,
    created_at   INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by   BLOB NOT NULL,
    archived_at  INTEGER
);
CREATE INDEX idx_preset_args_lookup
    ON preset_args(preset_id, verb);
CREATE INDEX idx_documents_workspace
    ON documents(workspace_id);
CREATE INDEX idx_documents_kind
    ON documents(doc_kind);
CREATE UNIQUE INDEX idx_documents_path
    ON documents(workspace_id, path) WHERE path IS NOT NULL;
CREATE UNIQUE INDEX idx_contexts_label
    ON contexts(label) WHERE label IS NOT NULL;
CREATE INDEX idx_contexts_workspace
    ON contexts(workspace_id) WHERE workspace_id IS NOT NULL;
CREATE UNIQUE INDEX idx_edges_structural_unique
    ON context_edges(source_id, target_id) WHERE kind = 'structural';
CREATE INDEX idx_edges_source ON context_edges(source_id);
CREATE INDEX idx_edges_target ON context_edges(target_id);
CREATE INDEX idx_binding_instances_lookup
    ON context_binding_instances(instance_id);
CREATE INDEX idx_binding_names_target
    ON context_binding_names(context_id, instance_id, original_tool);
CREATE INDEX idx_ctx_env ON context_env(context_id);
CREATE INDEX idx_hooks_phase_priority
    ON hooks(phase, priority, insertion_idx);
CREATE INDEX idx_hooks_kaish_script_id
    ON hooks(action_kaish_script_id);
CREATE INDEX idx_cache_breakpoints_ctx
    ON cache_breakpoints(context_id);
CREATE INDEX idx_cast_slots_backend ON cast_slots(backend_id);
CREATE INDEX idx_model_aliases_backend ON model_aliases(backend_id);
CREATE TRIGGER roster_entity_context_must_exist
BEFORE INSERT ON roster_entity
FOR EACH ROW WHEN NEW.entity_kind = 'context' AND NOT EXISTS (
    SELECT 1 FROM contexts WHERE context_id = NEW.entity_id
)
BEGIN
    SELECT RAISE(ABORT, 'roster_entity: entity_kind=context but entity_id has no contexts row — refusing a source-asserted identity the kernel never minted');
END;
CREATE INDEX idx_roster_presence_entity
    ON roster_presence(entity_kind, entity_id);
CREATE INDEX idx_approvals_status_created
    ON approvals(status, created_at);
CREATE INDEX idx_approvals_context_created
    ON approvals(context_id, created_at);
CREATE INDEX idx_approval_ask_statements_digest
    ON approval_ask_statements(statement_digest);
CREATE TRIGGER approvals_decided_is_immutable
BEFORE UPDATE OF status ON approvals
FOR EACH ROW WHEN OLD.status IN ('allowed', 'denied', 'expired', 'abandoned')
BEGIN
    SELECT RAISE(ABORT, 'approval already reached a terminal status; re-deciding is refused (guarantee 6)');
END;
CREATE INDEX idx_approval_rules_active
    ON approval_rules(statement_digest, authorized_label) WHERE revoked_at IS NULL;
CREATE TRIGGER approval_rules_reject_free_variable_allow_rules
BEFORE INSERT ON approval_rules
FOR EACH ROW WHEN NEW.allow = 1 AND COALESCE(
    (SELECT has_free_vars FROM approval_statements WHERE statement_digest = NEW.statement_digest), 1
) = 1
BEGIN
    SELECT RAISE(ABORT, 'refusing an allow-always rule: statement has a free variable, or its digest is unrecorded (guarantee 3, fail-closed)');
END;
CREATE INDEX idx_rc_runs_context_started
    ON rc_runs(context_id, started_at);
COMMIT;
