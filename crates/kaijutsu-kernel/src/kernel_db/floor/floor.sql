PRAGMA foreign_keys = OFF;
PRAGMA ignore_check_constraints = ON;
CREATE TABLE actor_assignments (
    assignment_id BLOB PRIMARY KEY NOT NULL CHECK(length(assignment_id) = 16),
    requester BLOB NOT NULL REFERENCES characters(principal_id),
    reply_to BLOB NOT NULL CHECK(length(reply_to) = 16),
    worker BLOB NOT NULL CHECK(length(worker) = 16 AND worker != reply_to),
    created_at INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued', 'open', 'replying', 'complete', 'cancelled')),
    completed_at INTEGER,
    supervisor_context BLOB REFERENCES contexts(context_id)
);
CREATE TABLE actor_board_owners (
    board_id BLOB NOT NULL PRIMARY KEY REFERENCES boards(board_id),
    instance_id BLOB NOT NULL CHECK (length(instance_id) = 16),
    slug TEXT NOT NULL CHECK (length(slug) > 0),
    UNIQUE (instance_id, slug)
);
CREATE TABLE actor_checkpoints (
    context_id BLOB NOT NULL PRIMARY KEY REFERENCES actor_memberships(context_id),
    instance_id BLOB NOT NULL CHECK(length(instance_id) = 16),
    label TEXT NOT NULL,
    supervisor BLOB NOT NULL REFERENCES contexts(context_id),
    supervisor_actor BLOB CHECK(length(supervisor_actor) = 16),
    handoff TEXT,
    state TEXT NOT NULL CHECK(state IN ('dormant', 'resumed', 'retired')),
    successor BLOB UNIQUE REFERENCES contexts(context_id),
    CHECK((state = 'resumed') = (successor IS NOT NULL))
);
CREATE TABLE actor_checks (
    operation_id TEXT PRIMARY KEY NOT NULL,
    context_id BLOB NOT NULL REFERENCES actor_memberships(context_id),
    source_turn BLOB NOT NULL REFERENCES turns(turn_id)
);
CREATE TABLE actor_context_reminders (
    context_id BLOB NOT NULL PRIMARY KEY REFERENCES actor_memberships(context_id),
    band INTEGER NOT NULL CHECK (band IN (25, 50, 75, 90))
);
CREATE TABLE actor_inbox (
    message_id BLOB NOT NULL PRIMARY KEY REFERENCES actor_messages(message_id),
    statement TEXT NOT NULL
);
CREATE TABLE actor_memberships (
    context_id BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id),
    instance_id BLOB NOT NULL CHECK (length(instance_id) = 16),
    performer BLOB NOT NULL REFERENCES characters(principal_id),
    generation INTEGER NOT NULL CHECK (generation > 0),
    current INTEGER NOT NULL CHECK (current IN (0, 1)),
    UNIQUE (instance_id, generation)
);
CREATE TABLE actor_messages (
    message_id BLOB NOT NULL PRIMARY KEY CHECK(length(message_id) = 16),
    assignment_id BLOB NOT NULL REFERENCES actor_assignments(assignment_id),
    kind TEXT NOT NULL CHECK(kind IN ('assignment', 'result')),
    source_context BLOB NOT NULL REFERENCES actor_memberships(context_id),
    performer BLOB NOT NULL REFERENCES characters(principal_id),
    requester BLOB NOT NULL REFERENCES characters(principal_id),
    source_turn BLOB NOT NULL REFERENCES turns(turn_id),
    source_call TEXT,
    body TEXT NOT NULL CHECK(length(body) > 0),
    created_at INTEGER NOT NULL,
    delivered_block TEXT UNIQUE,
    delivered_at INTEGER,
    CHECK((delivered_block IS NULL) = (delivered_at IS NULL)),
    UNIQUE(assignment_id, kind)
);
CREATE TABLE actor_post_authors (
    block_key TEXT NOT NULL PRIMARY KEY,
    board_id BLOB NOT NULL REFERENCES actor_board_owners(board_id),
    instance_id BLOB NOT NULL CHECK (length(instance_id) = 16),
    context_id BLOB NOT NULL REFERENCES actor_memberships(context_id)
);
CREATE TABLE agent_sessions (
    agent         TEXT NOT NULL CHECK (agent != ''),
    session_id    TEXT NOT NULL CHECK (session_id != ''),
    subagent_id   TEXT NOT NULL DEFAULT '',
    subagent_type TEXT,
    context_id    BLOB NOT NULL UNIQUE REFERENCES contexts(context_id) ON DELETE CASCADE,
    created_at    INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (agent, session_id, subagent_id)
);
CREATE TABLE approval_ask_statements (
    request_id       TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    stmt_seq         INTEGER NOT NULL,
    statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
    PRIMARY KEY (request_id, stmt_seq)
);
CREATE TABLE approval_board_posts (
    request_id  TEXT NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    document_id BLOB NOT NULL,
    block_id    TEXT NOT NULL,
    board_id    BLOB NOT NULL
);
CREATE TABLE approval_changes (
    request_id TEXT    NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    generation INTEGER NOT NULL
);
CREATE TABLE approval_console_proposals (
    request_id TEXT    NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    assist_ctx BLOB    NOT NULL,
    epoch      INTEGER NOT NULL,
    op         TEXT    NOT NULL,
    payload    TEXT    NOT NULL,
    digest     TEXT    NOT NULL,
    run_state  TEXT    NOT NULL CHECK (run_state IN ('waiting', 'running', 'done', 'failed', 'unknown')),
    result     TEXT
);
CREATE TABLE approval_drift_blocks (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    block_id TEXT NOT NULL
);
CREATE TABLE approval_env (
    request_id TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    name       TEXT    NOT NULL,
    value      TEXT,
    PRIMARY KEY (request_id, seq)
);
CREATE TABLE approval_events (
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
CREATE TABLE approval_options (
    request_id TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    option_id  TEXT    NOT NULL,
    label      TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    PRIMARY KEY (request_id, seq)
);
CREATE TABLE approval_pair_handoffs (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    released INTEGER NOT NULL DEFAULT 0 CHECK (released IN (0, 1)),
    abandoned_reason TEXT
);
CREATE TABLE approval_person_asks (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE
);
CREATE TABLE approval_redemptions (
    request_id  TEXT    NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    redeemed_at INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE approval_refusal_turns (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    turn_id BLOB NOT NULL
);
CREATE TABLE approval_refusals (
    request_id     TEXT    NOT NULL REFERENCES approvals(request_id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL,
    reason         TEXT    NOT NULL,
    actor          BLOB,
    actor_context  BLOB,
    created_at     INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (request_id, seq)
);
CREATE TABLE approval_rule_families (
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
CREATE TABLE approval_rules (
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
CREATE TABLE approval_signals (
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
CREATE TABLE approval_statement_args (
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
CREATE TABLE approval_statement_commands (
    statement_digest TEXT    NOT NULL REFERENCES approval_statements(statement_digest),
    cmd_seq          INTEGER NOT NULL,
    name             TEXT    NOT NULL,
    backgrounded     INTEGER NOT NULL,
    PRIMARY KEY (statement_digest, cmd_seq)
);
CREATE TABLE approval_statement_redirects (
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
CREATE TABLE approval_statement_vars (
    statement_digest TEXT NOT NULL,
    name             TEXT NOT NULL,
    binding          TEXT NOT NULL,
    PRIMARY KEY (statement_digest, name),
    FOREIGN KEY (statement_digest) REFERENCES approval_statements(statement_digest)
);
CREATE TABLE approval_statements (
    statement_digest TEXT    NOT NULL PRIMARY KEY,
    rendered          TEXT    NOT NULL,
    statement_kind    TEXT    NOT NULL,
    -- Cached from approval_statement_vars: 1 iff any binding = 'free'.
    has_free_vars     INTEGER NOT NULL,
    created_at        INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE approval_tool_calls (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    block_id TEXT NOT NULL
);
CREATE TABLE approvals (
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
CREATE TABLE attachments (
    track_id              TEXT    NOT NULL REFERENCES tracks(track_id) ON DELETE CASCADE,
    context_id            BLOB    NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    wakeup_every          INTEGER NOT NULL,        -- beat divisor: wake this context every N beats
    rotate_every_phrases  INTEGER,                 -- NULL = never auto-rotate
    ooda_armed            INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (track_id, context_id)
);
CREATE TABLE authority_denials (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    context_id BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    entry      TEXT NOT NULL CHECK (entry != ''),
    placement  TEXT NOT NULL CHECK (placement IN ('native', 'client')),
    file       TEXT NOT NULL CHECK (file != ''),
    created_at INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE backend_models (
    backend_id     BLOB NOT NULL REFERENCES backends(backend_id) ON DELETE CASCADE,
    model_id       TEXT NOT NULL,
    context_window INTEGER CHECK (context_window IS NULL OR context_window > 0),
    extra          TEXT,
    -- This model's own tunables on this backend. A binding copies them into a
    -- slot whose own column is NULL.
    max_tokens      INTEGER CHECK (max_tokens IS NULL OR max_tokens > 0),
    temperature     REAL    CHECK (temperature IS NULL OR (temperature >= 0.0 AND temperature <= 2.0)),
    top_p           REAL    CHECK (top_p IS NULL OR (top_p > 0.0 AND top_p <= 1.0)),
    effort          TEXT,
    thinking_budget INTEGER CHECK (thinking_budget IS NULL OR thinking_budget > 0),
    thinking_style  TEXT,
    -- The prompt profile of an embedding model (plain, qwen3, embeddinggemma):
    -- which task prefixes the semantic index adds to its inputs. NULL for a
    -- model the index has not been told how to prompt.
    embedding_profile TEXT,
    PRIMARY KEY (backend_id, model_id)
);
CREATE TABLE backends (
    backend_id           BLOB NOT NULL PRIMARY KEY,
    name                 TEXT NOT NULL UNIQUE,
    kind                 TEXT NOT NULL,
    base_url             TEXT,
    api_key_env          TEXT,
    api_key_file         TEXT,
    key_optional         INTEGER NOT NULL DEFAULT 0,
    request_timeout_secs INTEGER CHECK (request_timeout_secs IS NULL OR request_timeout_secs > 0),
    idle_timeout_secs    INTEGER CHECK (idle_timeout_secs IS NULL OR idle_timeout_secs > 0),
    max_concurrent       INTEGER CHECK (max_concurrent IS NULL OR max_concurrent > 0),
    created_at           INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    created_by           BLOB NOT NULL
);
CREATE TABLE block_chunks (
    document_id  BLOB    NOT NULL,
    principal_id BLOB    NOT NULL,
    seq          INTEGER NOT NULL,
    chunk_no     INTEGER NOT NULL CHECK (chunk_no >= 0),
    body         TEXT    NOT NULL,
    PRIMARY KEY (document_id, principal_id, seq, chunk_no),
    FOREIGN KEY (document_id, principal_id, seq)
        REFERENCES blocks(document_id, principal_id, seq) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE block_payloads (
    document_id    BLOB    NOT NULL,
    principal_id   BLOB    NOT NULL,
    seq            INTEGER NOT NULL,
    tool_input     TEXT,
    stderr         TEXT,
    signature      TEXT,
    summary        TEXT,
    output         TEXT,
    error          TEXT,
    notification   TEXT,
    resource       TEXT,
    model_content  TEXT,
    shell_envelope TEXT,
    provider_payload TEXT,
    style_spans    TEXT,
    PRIMARY KEY (document_id, principal_id, seq),
    FOREIGN KEY (document_id, principal_id, seq)
        REFERENCES blocks(document_id, principal_id, seq) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE block_provenance (
    context_id    BLOB    NOT NULL,
    principal_id  BLOB    NOT NULL,
    block_seq     INTEGER NOT NULL,
    transform     TEXT    NOT NULL,
    version       INTEGER NOT NULL,
    original      BLOB    NOT NULL,
    created_at    INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (context_id, principal_id, block_seq, transform),
    FOREIGN KEY (context_id) REFERENCES documents(document_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE block_row_divergences (
    divergence_id INTEGER PRIMARY KEY,
    document_id   BLOB    NOT NULL,
    detected_at   INTEGER NOT NULL,
    principal_id  BLOB,
    seq           INTEGER,
    field         TEXT    NOT NULL,
    detail        TEXT    NOT NULL,
    last_seen_at  INTEGER NOT NULL DEFAULT 0,
    seen_count    INTEGER NOT NULL DEFAULT 1 CHECK (seen_count >= 1)
);
CREATE TABLE blocks (
    document_id   BLOB    NOT NULL REFERENCES documents(document_id) ON DELETE CASCADE,
    principal_id  BLOB    NOT NULL,
    seq           INTEGER NOT NULL CHECK (seq >= 0),
    order_key     TEXT    NOT NULL,
    tick          INTEGER,
    track         TEXT,
    parent_context      BLOB,
    parent_principal    BLOB,
    parent_seq          INTEGER,
    tool_call_context   BLOB,
    tool_call_principal BLOB,
    tool_call_seq       INTEGER,
    edge_context        BLOB,
    edge_principal      BLOB,
    edge_seq            INTEGER,
    edge_shown    INTEGER,
    role          TEXT    NOT NULL,
    kind          TEXT    NOT NULL,
    status        TEXT    NOT NULL,
    content_type  TEXT    NOT NULL,
    task_status   TEXT    NOT NULL,
    collapsed     INTEGER NOT NULL DEFAULT 0 CHECK (collapsed IN (0, 1)),
    ephemeral     INTEGER NOT NULL DEFAULT 0 CHECK (ephemeral IN (0, 1)),
    excluded      INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0, 1)),
    turn_scoped   INTEGER NOT NULL DEFAULT 0 CHECK (turn_scoped IN (0, 1)),
    is_error      INTEGER NOT NULL DEFAULT 0 CHECK (is_error IN (0, 1)),
    edited_since_ingest INTEGER NOT NULL DEFAULT 0 CHECK (edited_since_ingest IN (0, 1)),
    exit_code     INTEGER,
    tool_kind     TEXT,
    tool_name     TEXT,
    tool_use_id   TEXT,
    source_context BLOB,
    source_model  TEXT,
    drift_kind    TEXT,
    file_path     TEXT,
    input_source  TEXT,
    provenance_transform TEXT,
    provenance_version   INTEGER,
    -- Characters of text across the block's chunks.
    char_len      INTEGER NOT NULL DEFAULT 0 CHECK (char_len >= 0),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    deleted_at    INTEGER,
    PRIMARY KEY (document_id, principal_id, seq)
) WITHOUT ROWID;
CREATE TABLE board_topics (
    document_id     BLOB NOT NULL PRIMARY KEY
        REFERENCES documents(document_id) ON DELETE CASCADE,
    board_id        BLOB NOT NULL REFERENCES boards(board_id),
    slug            TEXT NOT NULL,
    title           TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'resolved', 'pinned', 'archived')),
    locked          INTEGER NOT NULL DEFAULT 0,
    tags            TEXT NOT NULL DEFAULT '[]',
    promoted_from   BLOB REFERENCES board_topics(document_id) ON DELETE SET NULL,
    created_by      BLOB NOT NULL,
    created_at      INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    last_post_at    INTEGER NOT NULL,
    post_count      INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE boards (
    board_id        BLOB NOT NULL PRIMARY KEY,
    -- Non-NULL for character boards; NULL for context boards (referenced by
    -- `contexts.board_id` across a context's rotation lineage).
    owner_character BLOB REFERENCES characters(principal_id),
    slug            TEXT,
    description     TEXT NOT NULL DEFAULT '',
    write_policy    TEXT NOT NULL DEFAULT 'open'
        CHECK (write_policy IN ('open', 'curated', 'locked')),
    created_by      BLOB NOT NULL,
    created_at      INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    archived_at     INTEGER,
    CHECK (
        (owner_character IS NOT NULL AND slug IS NOT NULL)
        OR (owner_character IS NULL AND slug IS NULL)
    )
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
CREATE TABLE cas_reads (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    read_at    INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    performer  BLOB NOT NULL,
    requester  BLOB NOT NULL,
    context_id BLOB,
    hash       TEXT CHECK (hash IS NULL OR hash != ''),
    route      TEXT NOT NULL CHECK (route != ''),
    allowed    INTEGER NOT NULL CHECK (allowed IN (0, 1))
);
CREATE TABLE character_model_hosted_tool_domains (
    principal_id BLOB NOT NULL,
    name         TEXT NOT NULL,
    domain       TEXT NOT NULL CHECK (domain <> ''),
    rule         TEXT NOT NULL CHECK (rule IN ('allow', 'block')),
    PRIMARY KEY (principal_id, name, domain),
    FOREIGN KEY (principal_id, name) REFERENCES character_model_hosted_tools(principal_id, name) ON DELETE CASCADE
);
CREATE TABLE character_model_hosted_tools (
    principal_id BLOB    NOT NULL REFERENCES characters(principal_id),
    name         TEXT    NOT NULL CHECK (name <> ''),
    wire_type    TEXT    NOT NULL CHECK (wire_type <> ''),
    max_uses     INTEGER CHECK (max_uses IS NULL OR max_uses > 0),
    PRIMARY KEY (principal_id, name)
);
CREATE TABLE character_models (
    principal_id    BLOB NOT NULL PRIMARY KEY REFERENCES characters(principal_id),
    backend_id      BLOB NOT NULL REFERENCES backends(backend_id),
    model           TEXT NOT NULL CHECK (model != ''),
    max_tokens      INTEGER CHECK (max_tokens IS NULL OR max_tokens > 0),
    temperature     REAL    CHECK (temperature IS NULL OR (temperature >= 0.0 AND temperature <= 2.0)),
    top_p           REAL    CHECK (top_p IS NULL OR (top_p > 0.0 AND top_p <= 1.0)),
    effort          TEXT,
    thinking_budget INTEGER CHECK (thinking_budget IS NULL OR thinking_budget > 0),
    thinking_style  TEXT,
    decide          TEXT CHECK (decide IS NULL OR decide != ''),
    -- The shell output a model reads whole, in KiB; NULL is the kernel default.
    preview_kib     INTEGER CHECK (preview_kib IS NULL OR preview_kib > 0),
    -- The most tokens a context of this character should hold. A context slot
    -- copies the smaller of this and the model's window as `context_window`.
    context_cap     INTEGER CHECK (context_cap IS NULL OR context_cap > 0),
    -- The ChatGPT plan route's `text.verbosity` and reasoning summary; NULL
    -- sends no `text` field and asks for `auto`.
    verbosity       TEXT CHECK (verbosity IS NULL OR verbosity IN ('low', 'medium', 'high')),
    reasoning_summary TEXT CHECK (reasoning_summary IS NULL OR reasoning_summary IN ('none', 'auto', 'concise', 'detailed')),
    -- Whether the plan route replays a derived `phase` on assistant
    -- messages; NULL is off.
    replay_phase    TEXT CHECK (replay_phase IS NULL OR replay_phase IN ('on', 'off'))
);
CREATE TABLE character_slots (
    principal_id    BLOB NOT NULL REFERENCES characters(principal_id),
    role            TEXT NOT NULL,
    backend_id      BLOB NOT NULL REFERENCES backends(backend_id),
    model           TEXT NOT NULL CHECK (model != ''),
    max_tokens      INTEGER CHECK (max_tokens IS NULL OR max_tokens > 0),
    temperature     REAL    CHECK (temperature IS NULL OR (temperature >= 0.0 AND temperature <= 2.0)),
    top_p           REAL    CHECK (top_p IS NULL OR (top_p > 0.0 AND top_p <= 1.0)),
    effort          TEXT,
    thinking_budget INTEGER CHECK (thinking_budget IS NULL OR thinking_budget > 0),
    thinking_style  TEXT,
    PRIMARY KEY (principal_id, role)
);
CREATE TABLE characters (
    principal_id     BLOB NOT NULL PRIMARY KEY,
    name             TEXT NOT NULL UNIQUE,
    created_at       INTEGER NOT NULL,
    -- Characters retire; they are never deleted. NULL = live.
    retired_at       INTEGER,
    -- The character's handoff-log context, minted lazily by the first `kj
    -- handoff note`/`tail` that needs one (docs/character.md, "The handoff
    -- is an ordinary context"). ON DELETE SET NULL rather than CASCADE: an
    -- archived context is retained work, not a reason to disown the sheet
    -- row that points at it.
    handoff_ctx      BLOB REFERENCES contexts(context_id) ON DELETE SET NULL,
    -- A root character is a person: the contexts it performs run no model
    -- turns, and the gate layers decide its kj requests as they decide any
    -- performer's. Accountability itself is a relation between contexts, not
    -- a column here — see docs/character.md, "Roots and rotation".
    root             INTEGER NOT NULL DEFAULT 0,
    -- A root character's root console: the one context of it with no senpai
    -- (docs/senpai-kohai.md, "The model"). A rotation of the root console
    -- moves the pointer in the commit, as it moves `handoff_ctx`.
    root_ctx         BLOB REFERENCES contexts(context_id) ON DELETE SET NULL,
    -- The directory under /config/rc/ whose lifecycle scripts this
    -- character's contexts run. NULL until set.
    rc_dir           TEXT,
    -- A root character's console and MCP hub: contexts the kernel finds by
    -- pointer. A rotation moves a pointer at its commit, as it moves root_ctx.
    console_ctx      BLOB REFERENCES contexts(context_id) ON DELETE SET NULL,
    mcp_hub_ctx      BLOB REFERENCES contexts(context_id) ON DELETE SET NULL,
    -- Whether this character's contexts accept `kj ping` wake signals.
    -- Default 1 (accepted); 0 refuses pings with a clear error.
    accepts_pings    INTEGER NOT NULL DEFAULT 1,
    -- Set once the kernel has loaded this character's authority file; from
    -- then on a missing or malformed file grants nothing. Never cleared.
    authority_latched INTEGER NOT NULL DEFAULT 0,
    -- Default guardian character for contexts performed by this character.
    guardian_id      BLOB,
    -- Whether this character may read stored objects (`kj cas get|info|ls`,
    -- `/v/cas` through a shell or SFTP). Default 1; only a person changes it.
    reads_cas        INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE client_views (
    client_id   TEXT    NOT NULL PRIMARY KEY,
    context_id  BLOB    NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE TABLE console_assists (
    assist_ctx  BLOB    NOT NULL PRIMARY KEY REFERENCES contexts(context_id),
    owner_id    BLOB    NOT NULL UNIQUE,
    console_ctx BLOB    NOT NULL REFERENCES contexts(context_id),
    actor_id    BLOB    NOT NULL REFERENCES internal_actors(principal_id),
    epoch       INTEGER NOT NULL,
    stopped_at  INTEGER
);
CREATE TABLE context_binding_activations (
    context_id BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    capability TEXT NOT NULL,
    PRIMARY KEY (context_id, capability)
);
CREATE TABLE context_binding_authorities (
    context_id BLOB NOT NULL REFERENCES context_bindings(context_id) ON DELETE CASCADE,
    authority  TEXT NOT NULL,
    PRIMARY KEY (context_id, authority)
);
CREATE TABLE context_binding_basis (
    context_id BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    capability TEXT NOT NULL,
    PRIMARY KEY (context_id, capability)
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
CREATE TABLE context_binding_revocations (
    context_id BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    capability TEXT NOT NULL,
    PRIMARY KEY (context_id, capability)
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
    updated_at    INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE context_character_migration_report (
    report_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT    NOT NULL,
    context_id  BLOB    REFERENCES contexts(context_id) ON DELETE CASCADE,
    note        TEXT    NOT NULL,
    recorded_at INTEGER NOT NULL,
    principal_id BLOB   REFERENCES characters(principal_id) ON DELETE CASCADE
);
CREATE TABLE context_continuations (
    context_id     BLOB    NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    epoch          INTEGER NOT NULL,
    opened_at      INTEGER NOT NULL,
    last_request_at INTEGER,
    yielded_at     INTEGER,
    signed_off_at  INTEGER,
    invalidated_through INTEGER NOT NULL DEFAULT 0,
    -- `kj interrupt`/RPC interruptContext's own durable fact, distinct from
    -- `signed_off_at` (the performer's own `kj handoff signoff` close).
    -- Refuses automatic resume until the next epoch clears both.
    interrupted_at INTEGER,
    interrupted_by BLOB
);
CREATE TABLE context_control_layers (
    context_id BLOB    NOT NULL,
    seq        INTEGER NOT NULL,
    layer      INTEGER NOT NULL,
    weight     REAL    NOT NULL,
    PRIMARY KEY (context_id, seq, layer),
    FOREIGN KEY (context_id, seq) REFERENCES context_controls(context_id, seq) ON DELETE CASCADE
);
CREATE TABLE context_controls (
    context_id BLOB    NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    vector     TEXT    NOT NULL,
    op         TEXT    NOT NULL,
    strength   REAL    NOT NULL,
    PRIMARY KEY (context_id, seq)
);
CREATE TABLE context_edges (
    edge_id    BLOB NOT NULL PRIMARY KEY,
    source_id  BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    target_id  BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    metadata   TEXT,
    created_at INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE context_egress (
    context_id BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    host       TEXT NOT NULL,
    PRIMARY KEY (context_id, host)
);
CREATE TABLE context_env (
    context_id BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL,
    PRIMARY KEY (context_id, key)
);
CREATE TABLE context_execution (
    context_id  BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    provider    TEXT NOT NULL,
    workspace   TEXT NOT NULL,
    generation  TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    rel_cwd     TEXT NOT NULL DEFAULT ''
);
CREATE TABLE context_hydration (
    context_id  BLOB    NOT NULL PRIMARY KEY
        REFERENCES contexts(context_id) ON DELETE CASCADE,
    marker      TEXT    NOT NULL,
    window_size INTEGER NOT NULL
);
CREATE TABLE context_rotations (
    successor_id   BLOB    NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    predecessor_id BLOB    NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    started_at     INTEGER NOT NULL
);
CREATE TABLE context_shadows (
    context_id BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    kind       TEXT NOT NULL CHECK (kind != '')
);
CREATE TABLE context_shell (
    context_id  BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    cwd         TEXT,
    updated_at  INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE context_slot_hosted_tool_domains (
    context_id BLOB NOT NULL,
    role       TEXT NOT NULL,
    name       TEXT NOT NULL,
    domain     TEXT NOT NULL CHECK (domain <> ''),
    rule       TEXT NOT NULL CHECK (rule IN ('allow', 'block')),
    PRIMARY KEY (context_id, role, name, domain),
    FOREIGN KEY (context_id, role, name) REFERENCES context_slot_hosted_tools(context_id, role, name)
);
CREATE TABLE context_slot_hosted_tools (
    context_id BLOB    NOT NULL,
    role       TEXT    NOT NULL,
    name       TEXT    NOT NULL CHECK (name <> ''),
    wire_type  TEXT    NOT NULL CHECK (wire_type <> ''),
    max_uses   INTEGER CHECK (max_uses IS NULL OR max_uses > 0),
    PRIMARY KEY (context_id, role, name),
    FOREIGN KEY (context_id, role) REFERENCES context_slots(context_id, role)
);
CREATE TABLE context_slots (
    context_id      BLOB    NOT NULL REFERENCES contexts(context_id),
    role            TEXT    NOT NULL,
    backend_id      BLOB    NOT NULL REFERENCES backends(backend_id),
    model           TEXT    NOT NULL CHECK (model != ''),
    max_tokens      INTEGER CHECK (max_tokens IS NULL OR max_tokens > 0),
    context_window  INTEGER CHECK (context_window IS NULL OR context_window > 0),
    temperature     REAL    CHECK (temperature IS NULL OR (temperature >= 0.0 AND temperature <= 2.0)),
    top_p           REAL    CHECK (top_p IS NULL OR (top_p > 0.0 AND top_p <= 1.0)),
    effort          TEXT,
    thinking_budget INTEGER CHECK (thinking_budget IS NULL OR thinking_budget > 0),
    thinking_style  TEXT,
    decide          TEXT CHECK (decide IS NULL OR decide != ''),
    preview_kib     INTEGER CHECK (preview_kib IS NULL OR preview_kib > 0),
    verbosity       TEXT CHECK (verbosity IS NULL OR verbosity IN ('low', 'medium', 'high')),
    reasoning_summary TEXT CHECK (reasoning_summary IS NULL OR reasoning_summary IN ('none', 'auto', 'concise', 'detailed')),
    replay_phase    TEXT CHECK (replay_phase IS NULL OR replay_phase IN ('on', 'off')),
    PRIMARY KEY (context_id, role)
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
    cache_ttl_secs     INTEGER NOT NULL DEFAULT 0,
    updated_at         INTEGER NOT NULL
);
CREATE TABLE context_watches (
    watch_id         INTEGER PRIMARY KEY AUTOINCREMENT,
    context_id       BLOB    NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    kind             TEXT    NOT NULL CHECK (kind IN ('path')),
    target           TEXT    NOT NULL,
    host_path        TEXT    NOT NULL,
    created_by       BLOB    NOT NULL,
    created_at       INTEGER NOT NULL,
    changes          INTEGER NOT NULL DEFAULT 0 CHECK (changes >= 0),
    first_change_at  INTEGER,
    last_change_at   INTEGER,
    present          INTEGER,
    delivered_at     INTEGER,
    stopped_at       INTEGER,
    UNIQUE (context_id, kind, target)
);
CREATE TABLE contexts (
    context_id   BLOB NOT NULL PRIMARY KEY
        REFERENCES documents(document_id) ON DELETE CASCADE,
    label        TEXT,
    system_prompt TEXT,
    context_state TEXT NOT NULL DEFAULT 'live',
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
    pinned_slot  INTEGER CHECK (pinned_slot BETWEEN 0 AND 9),
    demoted_at   INTEGER,
    paused_at    INTEGER,
    -- Advisory hostname the registering client self-reported at creation
    -- (NULL = unknown). See `ContextRow::origin_host`'s doc comment.
    origin_host  TEXT,
    -- The character performing this context (docs/senpai-kohai.md, "The
    -- model"); NULL for a context that runs no turns (the handoff log, the MCP
    -- hub, a score). A bare id like `created_by`: the kernel never reads
    -- `auth.db`. Triggers refuse a change once set.
    performer    BLOB,
    -- The context this one answers to. NULL only for a character's root
    -- console (`characters.root_ctx`); a trigger refuses any other change to
    -- NULL. `kj context set '<ctx>' --senpai '<ctx>'` is the one writer after creation.
    senpai_ctx   BLOB REFERENCES contexts(context_id),
    persona      TEXT,
    board_id     BLOB REFERENCES boards(board_id),
    -- Optional guardian character bound directly to this context.
    guardian_id  BLOB,
    -- 'client' when an external client drives the context and the kernel
    -- runs no turns in it; NULL otherwise. Written with the performer; a
    -- trigger refuses any later change.
    placement    TEXT CHECK (placement IS NULL OR placement = 'client')
);
CREATE TABLE council_assessments (
    decision_id        BLOB NOT NULL PRIMARY KEY REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    verdict            TEXT NOT NULL,
    risk_level         TEXT NOT NULL,
    user_authorization TEXT NOT NULL,
    rationale          TEXT NOT NULL
);
CREATE TABLE council_control_text (
    decision_id BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    location    TEXT    NOT NULL,
    token       TEXT    NOT NULL,
    PRIMARY KEY (decision_id, seq)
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
    created_at        INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)), advisory INTEGER NOT NULL DEFAULT 0,
    CHECK ((outcome = 'miss') = (miss_cause IS NOT NULL)),
    CHECK (
        (allow_at IS NULL) = (mass_floor IS NULL)
        AND (allow_at IS NULL) = (require_agree IS NULL)
    ),
    CHECK (require_agree IS NULL OR require_agree IN (0, 1)),
    CHECK ((agree IS NULL) = (spread IS NULL)),
    CHECK (agree IS NULL OR agree IN (0, 1))
);
CREATE TABLE council_described (
    decision_id BLOB    NOT NULL,
    read_idx    INTEGER NOT NULL,
    question_id TEXT    NOT NULL,
    body        TEXT    NOT NULL,
    PRIMARY KEY (decision_id, read_idx, question_id),
    FOREIGN KEY (decision_id, read_idx)
        REFERENCES council_reads(decision_id, read_idx) ON DELETE CASCADE
);
CREATE TABLE council_evidence (
    decision_id BLOB NOT NULL PRIMARY KEY REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    system_hash TEXT NOT NULL,
    prompt_hash TEXT NOT NULL,
    reply_hash  TEXT,
    served_model TEXT
);
CREATE TABLE council_observation_options (
    observation_id BLOB NOT NULL,
    question_id    TEXT NOT NULL,
    option         TEXT NOT NULL,
    logprob        REAL NOT NULL,
    probability    REAL NOT NULL,
    PRIMARY KEY (observation_id, question_id, option),
    FOREIGN KEY (observation_id, question_id)
        REFERENCES council_observation_questions(observation_id, question_id) ON DELETE CASCADE
);
CREATE TABLE council_observation_questions (
    observation_id BLOB NOT NULL REFERENCES council_observations(observation_id) ON DELETE CASCADE,
    question_id    TEXT NOT NULL,
    mass           REAL NOT NULL,
    confidence     REAL,
    PRIMARY KEY (observation_id, question_id)
);
CREATE TABLE council_observations (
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
CREATE TABLE council_pooled (
    decision_id BLOB NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    question_id TEXT NOT NULL,
    option      TEXT NOT NULL,
    probability REAL NOT NULL,
    PRIMARY KEY (decision_id, question_id, option)
);
CREATE TABLE council_programs (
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
CREATE TABLE council_read_options (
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
CREATE TABLE council_read_questions (
    decision_id BLOB    NOT NULL,
    read_idx    INTEGER NOT NULL,
    question_id TEXT    NOT NULL,
    mass        REAL    NOT NULL,
    confidence  REAL,
    PRIMARY KEY (decision_id, read_idx, question_id),
    FOREIGN KEY (decision_id, read_idx)
        REFERENCES council_reads(decision_id, read_idx) ON DELETE CASCADE
);
CREATE TABLE council_reads (
    decision_id     BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    read_idx        INTEGER NOT NULL,
    context_id      BLOB,
    snapshot        TEXT    NOT NULL,
    expected_head   TEXT,
    rendered_hash   TEXT    NOT NULL,
    PRIMARY KEY (decision_id, read_idx)
);
CREATE TABLE council_reviewer_skips (
    decision_id    BLOB    NOT NULL REFERENCES council_decisions(decision_id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL,
    principal_id   BLOB    NOT NULL,
    character_name TEXT    NOT NULL,
    PRIMARY KEY (decision_id, seq)
);
CREATE TABLE dirty_file_buffers (
    path              TEXT    NOT NULL PRIMARY KEY,
    context_id        BLOB    NOT NULL,
    loaded_generation INTEGER
        CHECK (loaded_generation IS NULL OR loaded_generation >= 0),
    dirtied_at        INTEGER NOT NULL
        DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE dismissed_held_drifts (
    block_id TEXT NOT NULL PRIMARY KEY
);
CREATE TABLE doc_snapshots (
    document_id BLOB    NOT NULL PRIMARY KEY,
    seq         INTEGER NOT NULL,
    version     INTEGER NOT NULL,
    state       BLOB    NOT NULL,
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
    created_by   BLOB NOT NULL,
    -- The document's mutation count as of the last transaction that wrote its
    -- block rows. Equals the journal's count (snapshot version plus replayed
    -- ops).
    version      INTEGER NOT NULL DEFAULT 0 CHECK (version >= 0),
    -- 1 once the document's block rows have been written, even when it has no
    -- blocks. Distinguishes a blockless document that was converted from one
    -- that was not.
    rows_written INTEGER NOT NULL DEFAULT 0 CHECK (rows_written IN (0, 1))
);
CREATE TABLE drift_deliveries (
    context_id  BLOB    NOT NULL REFERENCES documents(document_id) ON DELETE CASCADE,
    sender      BLOB    NOT NULL,
    delivery_seq INTEGER NOT NULL CHECK (delivery_seq > 0),
    block_seq   INTEGER NOT NULL CHECK (block_seq >= 0),
    PRIMARY KEY (context_id, sender, delivery_seq)
) WITHOUT ROWID;
CREATE TABLE editor_recovery_files (
    recovery_id BLOB    NOT NULL
        REFERENCES editor_recovery_sessions(recovery_id) ON DELETE CASCADE,
    position    INTEGER NOT NULL CHECK (position >= 0),
    path        TEXT    NOT NULL,
    visited     INTEGER NOT NULL CHECK (visited IN (0, 1)),
    cursor_line INTEGER NOT NULL DEFAULT 0 CHECK (cursor_line >= 0),
    cursor_col  INTEGER NOT NULL DEFAULT 0 CHECK (cursor_col >= 0),
    PRIMARY KEY (recovery_id, position)
);
CREATE TABLE editor_recovery_sessions (
    recovery_id       BLOB    NOT NULL PRIMARY KEY,
    opener_principal  BLOB    NOT NULL,
    opener_context_id BLOB    NOT NULL,
    current_index     INTEGER NOT NULL CHECK (current_index >= 0),
    opened_at         INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);
CREATE TABLE editor_registers (
    principal  BLOB    NOT NULL,
    name       TEXT    NOT NULL
        CHECK (length(name) = 1 AND (name GLOB '[0-9a-z]' OR name = '-')),
    shape      TEXT    NOT NULL CHECK (shape IN ('charwise', 'linewise', 'blockwise')),
    text       TEXT    NOT NULL,
    seq        INTEGER NOT NULL CHECK (seq > 0),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (principal, name)
);
CREATE TABLE embedding_config (
    id                INTEGER NOT NULL PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    enabled           INTEGER NOT NULL DEFAULT 1,
    backend_id        BLOB NOT NULL,
    model             TEXT NOT NULL CHECK (model != ''),
    dimensions        INTEGER NOT NULL CHECK (dimensions > 0),
    timeout_ms        INTEGER NOT NULL CHECK (timeout_ms > 0),
    max_in_flight     INTEGER NOT NULL CHECK (max_in_flight > 0),
    max_context_bytes INTEGER NOT NULL CHECK (max_context_bytes > 0),
    FOREIGN KEY (backend_id, model) REFERENCES backend_models(backend_id, model_id)
);
CREATE TABLE execution_notifications (
    kind TEXT NOT NULL CHECK (kind IN ('approval', 'shell')),
    source_id TEXT NOT NULL,
    message TEXT,
    block_id TEXT,
    suppressed_reason TEXT,
    resume_allowed INTEGER NOT NULL DEFAULT 1 CHECK (resume_allowed IN (0, 1)),
    PRIMARY KEY (kind, source_id),
    CHECK (block_id IS NULL OR (message IS NOT NULL AND suppressed_reason IS NULL))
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
    -- A VFS path read fresh at every fire, never snapshotted
    -- (`action_kind = 'kaish_path'`). Mutually exclusive with
    -- `action_kaish_body` — editing the file at this path reaches the
    -- running hook with no reinstall.
    action_kaish_path        TEXT,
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
CREATE TABLE internal_actors (
    principal_id BLOB NOT NULL PRIMARY KEY REFERENCES characters(principal_id),
    owner_id     BLOB NOT NULL UNIQUE,
    kind         TEXT NOT NULL CHECK (kind IN ('console_assist'))
);
CREATE TABLE kernel (
    singleton  INTEGER NOT NULL PRIMARY KEY DEFAULT 1
        CHECK (singleton = 1),
    id         BLOB    NOT NULL UNIQUE,
    founder    BLOB    NOT NULL,
    label      TEXT,
    created_at INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE kernel_migrations (
    name       TEXT    NOT NULL PRIMARY KEY,
    applied_at INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE ledger_generation (
    id         INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
    generation INTEGER NOT NULL
);
CREATE TABLE model_aliases (
    alias      TEXT NOT NULL PRIMARY KEY COLLATE NOCASE,
    backend_id BLOB NOT NULL REFERENCES backends(backend_id),
    model      TEXT NOT NULL CHECK (model != '')
);
CREATE TABLE model_prices (
    price_id              INTEGER PRIMARY KEY AUTOINCREMENT,
    provider              TEXT    NOT NULL CHECK (provider <> ''),
    model                 TEXT    NOT NULL CHECK (model <> ''),
    effective_from        INTEGER NOT NULL,
    input_micros          INTEGER NOT NULL CHECK (input_micros >= 0),
    output_micros         INTEGER NOT NULL CHECK (output_micros >= 0),
    cache_read_micros     INTEGER CHECK (cache_read_micros IS NULL OR cache_read_micros >= 0),
    cache_write_5m_micros INTEGER CHECK (cache_write_5m_micros IS NULL OR cache_write_5m_micros >= 0),
    cache_write_1h_micros INTEGER CHECK (cache_write_1h_micros IS NULL OR cache_write_1h_micros >= 0),
    source                TEXT    NOT NULL DEFAULT '',
    set_by                BLOB,
    created_at            INTEGER NOT NULL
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
    result_json TEXT,
    projected_at INTEGER,
    output_block_id TEXT,
    PRIMARY KEY (run_id, seq)
);
CREATE TABLE rc_runs (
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
CREATE TABLE rendition_index (
    content_id          TEXT NOT NULL,
    kind                TEXT NOT NULL,
    maker               TEXT NOT NULL,
    preset              TEXT NOT NULL DEFAULT '',
    shadow_context_id   BLOB NOT NULL,
    rendition_principal BLOB NOT NULL,
    rendition_seq       INTEGER NOT NULL,
    created_at          INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (content_id, kind, maker, preset),
    FOREIGN KEY (shadow_context_id, rendition_principal, rendition_seq)
        REFERENCES shadow_renditions(shadow_context_id, rendition_principal, rendition_seq) ON DELETE CASCADE
);
CREATE TABLE roster_activity (
    source          TEXT    NOT NULL,
    source_local_id TEXT    NOT NULL,
    live            INTEGER NOT NULL,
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
    entity_kind   TEXT NOT NULL,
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
    liveness_kind   TEXT NOT NULL,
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
    availability TEXT NOT NULL,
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
CREATE TABLE selection_wakes (
    wake_id TEXT PRIMARY KEY NOT NULL,
    context_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    actor_generation INTEGER NOT NULL,
    performer_id TEXT NOT NULL,
    requester_id TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    reply_floor INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    state TEXT NOT NULL,
    message_id TEXT,
    block_id TEXT,
    turn_id TEXT UNIQUE,
    reason TEXT
);
CREATE TABLE senpai_migration_report (
    context_id   BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    senpai_ctx   BLOB REFERENCES contexts(context_id) ON DELETE SET NULL,
    note         TEXT NOT NULL,
    old_reviewer BLOB,
    recorded_at  INTEGER NOT NULL
);
CREATE TABLE shadow_renditions (
    shadow_context_id   BLOB    NOT NULL REFERENCES context_shadows(context_id) ON DELETE CASCADE,
    rendition_principal BLOB    NOT NULL,
    rendition_seq       INTEGER NOT NULL,
    source_context_id   BLOB    NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    source_principal    BLOB    NOT NULL,
    source_seq          INTEGER NOT NULL,
    span_start          INTEGER CHECK (span_start IS NULL OR span_start >= 0),
    span_end            INTEGER,
    created_at          INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (shadow_context_id, rendition_principal, rendition_seq),
    CHECK ((span_start IS NULL) = (span_end IS NULL)),
    CHECK (span_end IS NULL OR span_end >= span_start)
);
CREATE TABLE side_calls (
    call_id               INTEGER PRIMARY KEY AUTOINCREMENT,
    context_id            BLOB    REFERENCES contexts(context_id),
    role                  TEXT    NOT NULL CHECK (role <> ''),
    provider              TEXT    NOT NULL CHECK (provider <> ''),
    model                 TEXT    NOT NULL CHECK (model <> ''),
    served_model          TEXT,
    started_at            INTEGER NOT NULL,
    input_tokens          INTEGER,
    output_tokens         INTEGER,
    cache_read_tokens     INTEGER,
    cache_write_tokens    INTEGER,
    cache_write_1h_tokens INTEGER,
    reasoning_tokens      INTEGER,
    reported_cost_micros  INTEGER CHECK (reported_cost_micros >= 0)
);
CREATE TABLE system_quiesce (
    singleton   INTEGER NOT NULL PRIMARY KEY DEFAULT 1
        CHECK (singleton = 1),
    -- Always supplied by the writer; the default is a floor, not the path.
    since       INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    quiesced_by BLOB    NOT NULL,
    reason      TEXT
);
CREATE TABLE tool_prices (
    price_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    provider        TEXT    NOT NULL CHECK (provider <> ''),
    tool            TEXT    NOT NULL CHECK (tool <> ''),
    effective_from  INTEGER NOT NULL,
    per_call_micros INTEGER NOT NULL CHECK (per_call_micros >= 0),
    source          TEXT    NOT NULL DEFAULT '',
    set_by          BLOB,
    created_at      INTEGER NOT NULL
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
    -- track's life (`docs/tracks.md`, "Clock sources"): a track sketched on the system clock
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
    deleted_at        INTEGER,
    -- Opt-in restart recovery (`kj transport autostart on`): when 1 and
    -- `playing = 1`, the beat scheduler re-attaches live contexts and resumes
    -- the clock on boot. Default 0 keeps ordinary and musician tracks dormant.
    autostart         INTEGER NOT NULL DEFAULT 0,
    -- The beat period in nanoseconds. `period_ms` holds it rounded to whole
    -- milliseconds, and is read only where this column is NULL.
    period_ns         INTEGER
);
CREATE TABLE turn_tool_uses (
    turn_id BLOB    NOT NULL REFERENCES turns(turn_id),
    tool    TEXT    NOT NULL CHECK (tool <> ''),
    calls   INTEGER NOT NULL CHECK (calls >= 0),
    PRIMARY KEY (turn_id, tool)
);
CREATE TABLE turns (
    turn_id            BLOB    NOT NULL PRIMARY KEY,
    context_id         BLOB    NOT NULL REFERENCES contexts(context_id),
    performer          BLOB    NOT NULL,
    role               TEXT    NOT NULL,
    provider           TEXT    NOT NULL,
    model              TEXT    NOT NULL,
    started_at         INTEGER NOT NULL,
    ended_at           INTEGER,
    stop_reason        TEXT,
    llm_calls          INTEGER NOT NULL DEFAULT 0,
    input_tokens       INTEGER NOT NULL DEFAULT 0,
    output_tokens      INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens   INTEGER NOT NULL DEFAULT 0,
    cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE well_known_contexts (
    role        TEXT NOT NULL PRIMARY KEY,
    context_id  BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    assigned_at INTEGER NOT NULL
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
INSERT INTO actor_assignments VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 'state-1', 1, X'01010101010101010101010101010101');
INSERT INTO actor_assignments VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 'state-2', 2, X'02020202020202020202020202020202');
INSERT INTO actor_board_owners VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'slug-1');
INSERT INTO actor_board_owners VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'slug-2');
INSERT INTO actor_checkpoints VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'label-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'handoff-1', 'state-1', X'01010101010101010101010101010101');
INSERT INTO actor_checkpoints VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'label-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'handoff-2', 'state-2', X'02020202020202020202020202020202');
INSERT INTO actor_checks VALUES('operation_id-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101');
INSERT INTO actor_checks VALUES('operation_id-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202');
INSERT INTO actor_context_reminders VALUES(X'01010101010101010101010101010101', 1);
INSERT INTO actor_context_reminders VALUES(X'02020202020202020202020202020202', 2);
INSERT INTO actor_inbox VALUES(X'01010101010101010101010101010101', 'statement-1');
INSERT INTO actor_inbox VALUES(X'02020202020202020202020202020202', 'statement-2');
INSERT INTO actor_memberships VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1);
INSERT INTO actor_memberships VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2);
INSERT INTO actor_messages VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'kind-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'source_call-1', 'body-1', 1, 'delivered_block-1', 1);
INSERT INTO actor_messages VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'kind-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'source_call-2', 'body-2', 2, 'delivered_block-2', 2);
INSERT INTO actor_post_authors VALUES('block_key-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101');
INSERT INTO actor_post_authors VALUES('block_key-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202');
INSERT INTO agent_sessions VALUES('agent-1', 'session_id-1', 'subagent_id-1', 'subagent_type-1', X'01010101010101010101010101010101', 1);
INSERT INTO agent_sessions VALUES('agent-2', 'session_id-2', 'subagent_id-2', 'subagent_type-2', X'02020202020202020202020202020202', 2);
INSERT INTO approval_ask_statements VALUES('request_id-1', 1, 'statement_digest-1');
INSERT INTO approval_ask_statements VALUES('request_id-2', 2, 'statement_digest-2');
INSERT INTO approval_board_posts VALUES('request_id-1', X'01010101010101010101010101010101', 'block_id-1', X'01010101010101010101010101010101');
INSERT INTO approval_board_posts VALUES('request_id-2', X'02020202020202020202020202020202', 'block_id-2', X'02020202020202020202020202020202');
INSERT INTO approval_changes VALUES('request_id-1', 1);
INSERT INTO approval_changes VALUES('request_id-2', 2);
INSERT INTO approval_console_proposals VALUES('request_id-1', X'01010101010101010101010101010101', 1, 'op-1', 'payload-1', 'digest-1', 'run_state-1', 'result-1');
INSERT INTO approval_console_proposals VALUES('request_id-2', X'02020202020202020202020202020202', 2, 'op-2', 'payload-2', 'digest-2', 'run_state-2', 'result-2');
INSERT INTO approval_drift_blocks VALUES('request_id-1', 'block_id-1');
INSERT INTO approval_drift_blocks VALUES('request_id-2', 'block_id-2');
INSERT INTO approval_env VALUES('request_id-1', 1, 'name-1', 'value-1');
INSERT INTO approval_env VALUES('request_id-2', 2, 'name-2', 'value-2');
INSERT INTO approval_events VALUES('request_id-1', 1, 'kind-1', X'01010101010101010101010101010101', 'decided_option-1', 'remember_scope-1', 'auto_reason-1', 'note-1', 1, X'01010101010101010101010101010101', X'01010101010101010101010101010101');
INSERT INTO approval_events VALUES('request_id-2', 2, 'kind-2', X'02020202020202020202020202020202', 'decided_option-2', 'remember_scope-2', 'auto_reason-2', 'note-2', 2, X'02020202020202020202020202020202', X'02020202020202020202020202020202');
INSERT INTO approval_options VALUES('request_id-1', 1, 'option_id-1', 'label-1', 'kind-1');
INSERT INTO approval_options VALUES('request_id-2', 2, 'option_id-2', 'label-2', 'kind-2');
INSERT INTO approval_pair_handoffs VALUES('request_id-1', 1, 'abandoned_reason-1');
INSERT INTO approval_pair_handoffs VALUES('request_id-2', 2, 'abandoned_reason-2');
INSERT INTO approval_person_asks VALUES('request_id-1');
INSERT INTO approval_person_asks VALUES('request_id-2');
INSERT INTO approval_redemptions VALUES('request_id-1', 1);
INSERT INTO approval_redemptions VALUES('request_id-2', 2);
INSERT INTO approval_refusal_turns VALUES('request_id-1', X'01010101010101010101010101010101');
INSERT INTO approval_refusal_turns VALUES('request_id-2', X'02020202020202020202020202020202');
INSERT INTO approval_refusals VALUES('request_id-1', 1, 'reason-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1);
INSERT INTO approval_refusals VALUES('request_id-2', 2, 'reason-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2);
INSERT INTO approval_rule_families VALUES('rule_id-1', 'family_key-1', 1, 'scope-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', 'request_id-1', 1, X'01010101010101010101010101010101');
INSERT INTO approval_rule_families VALUES('rule_id-2', 'family_key-2', 2, 'scope-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', 'request_id-2', 2, X'02020202020202020202020202020202');
INSERT INTO approval_rules VALUES('rule_id-1', 'statement_digest-1', 'authorized_label-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'scope-1', 1, 1, X'01010101010101010101010101010101', 'request_id-1', 1, X'01010101010101010101010101010101');
INSERT INTO approval_rules VALUES('rule_id-2', 'statement_digest-2', 'authorized_label-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'scope-2', 2, 2, X'02020202020202020202020202020202', 'request_id-2', 2, X'02020202020202020202020202020202');
INSERT INTO approval_signals VALUES('request_id-1', 1, 'source_kind-1', 'source_id-1', 'model_id-1', 'weight_hash-1', 1, 1, 'label-1', 0.5, 'verdict-1');
INSERT INTO approval_signals VALUES('request_id-2', 2, 'source_kind-2', 'source_id-2', 'model_id-2', 'weight_hash-2', 2, 2, 'label-2', 0.5, 'verdict-2');
INSERT INTO approval_statement_args VALUES('statement_digest-1', 1, 1, 'value_kind-1', 'value_text-1', 'redact_kind-1', 'fingerprint-1');
INSERT INTO approval_statement_args VALUES('statement_digest-2', 2, 2, 'value_kind-2', 'value_text-2', 'redact_kind-2', 'fingerprint-2');
INSERT INTO approval_statement_commands VALUES('statement_digest-1', 1, 'name-1', 1);
INSERT INTO approval_statement_commands VALUES('statement_digest-2', 2, 'name-2', 2);
INSERT INTO approval_statement_redirects VALUES('statement_digest-1', 1, 1, 'op-1', 'value_kind-1', 'value_text-1', 'redact_kind-1', 'fingerprint-1');
INSERT INTO approval_statement_redirects VALUES('statement_digest-2', 2, 2, 'op-2', 'value_kind-2', 'value_text-2', 'redact_kind-2', 'fingerprint-2');
INSERT INTO approval_statement_vars VALUES('statement_digest-1', 'name-1', 'binding-1');
INSERT INTO approval_statement_vars VALUES('statement_digest-2', 'name-2', 'binding-2');
INSERT INTO approval_statements VALUES('statement_digest-1', 'rendered-1', 'statement_kind-1', 1, 1);
INSERT INTO approval_statements VALUES('statement_digest-2', 'rendered-2', 'statement_kind-2', 2, 2);
INSERT INTO approval_tool_calls VALUES('request_id-1', 'block_id-1');
INSERT INTO approval_tool_calls VALUES('request_id-2', 'block_id-2');
INSERT INTO approvals VALUES('request_id-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'origin-1', 'instance-1', 'tool-1', 'hook_id-1', 'description-1', 'authorized_label-1', 'run_id-1', 'status-1', 1, 1, 1, X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', 'decided_option-1', 'remember_scope-1', 'auto_reason-1', 'cwd-1', 'exec_source-1', 'exec_stdin-1', 'command_block_id-1', 'output_block_id-1', 'pair_owner-1', 1);
INSERT INTO approvals VALUES('request_id-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'origin-2', 'instance-2', 'tool-2', 'hook_id-2', 'description-2', 'authorized_label-2', 'run_id-2', 'status-2', 2, 2, 2, X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', 'decided_option-2', 'remember_scope-2', 'auto_reason-2', 'cwd-2', 'exec_source-2', 'exec_stdin-2', 'command_block_id-2', 'output_block_id-2', 'pair_owner-2', 2);
INSERT INTO attachments VALUES('track_id-1', X'01010101010101010101010101010101', 1, 1, 1);
INSERT INTO attachments VALUES('track_id-2', X'02020202020202020202020202020202', 2, 2, 2);
INSERT INTO authority_denials VALUES(1, X'01010101010101010101010101010101', 'entry-1', 'placement-1', 'file-1', 1);
INSERT INTO authority_denials VALUES(2, X'02020202020202020202020202020202', 'entry-2', 'placement-2', 'file-2', 2);
INSERT INTO backend_models VALUES(X'01010101010101010101010101010101', 'model_id-1', 1, 'extra-1', 1, 0.5, 0.5, 'effort-1', 1, 'thinking_style-1', 'embedding_profile-1');
INSERT INTO backend_models VALUES(X'02020202020202020202020202020202', 'model_id-2', 2, 'extra-2', 2, 0.5, 0.5, 'effort-2', 2, 'thinking_style-2', 'embedding_profile-2');
INSERT INTO backends VALUES(X'01010101010101010101010101010101', 'name-1', 'kind-1', 'base_url-1', 'api_key_env-1', 'api_key_file-1', 1, 1, 1, 1, 1, X'01010101010101010101010101010101');
INSERT INTO backends VALUES(X'02020202020202020202020202020202', 'name-2', 'kind-2', 'base_url-2', 'api_key_env-2', 'api_key_file-2', 2, 2, 2, 2, 2, X'02020202020202020202020202020202');
INSERT INTO block_chunks VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1, 'body-1');
INSERT INTO block_chunks VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2, 'body-2');
INSERT INTO block_payloads VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 'tool_input-1', 'stderr-1', 'signature-1', 'summary-1', 'output-1', 'error-1', 'notification-1', 'resource-1', 'model_content-1', 'shell_envelope-1', 'provider_payload-1', 'style_spans-1');
INSERT INTO block_payloads VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 'tool_input-2', 'stderr-2', 'signature-2', 'summary-2', 'output-2', 'error-2', 'notification-2', 'resource-2', 'model_content-2', 'shell_envelope-2', 'provider_payload-2', 'style_spans-2');
INSERT INTO block_provenance VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 'transform-1', 1, X'01010101010101010101010101010101', 1);
INSERT INTO block_provenance VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 'transform-2', 2, X'02020202020202020202020202020202', 2);
INSERT INTO block_row_divergences VALUES(1, X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', 1, 'field-1', 'detail-1', 1, 1);
INSERT INTO block_row_divergences VALUES(2, X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', 2, 'field-2', 'detail-2', 2, 2);
INSERT INTO blocks VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 'order_key-1', 1, 'track-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1, 'role-1', 'kind-1', 'status-1', 'content_type-1', 'task_status-1', 1, 1, 1, 1, 1, 1, 1, 'tool_kind-1', 'tool_name-1', 'tool_use_id-1', X'01010101010101010101010101010101', 'source_model-1', 'drift_kind-1', 'file_path-1', 'input_source-1', 'provenance_transform-1', 1, 1, 1, 1, 1);
INSERT INTO blocks VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 'order_key-2', 2, 'track-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2, 'role-2', 'kind-2', 'status-2', 'content_type-2', 'task_status-2', 2, 2, 2, 2, 2, 2, 2, 'tool_kind-2', 'tool_name-2', 'tool_use_id-2', X'02020202020202020202020202020202', 'source_model-2', 'drift_kind-2', 'file_path-2', 'input_source-2', 'provenance_transform-2', 2, 2, 2, 2, 2);
INSERT INTO board_topics VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'slug-1', 'title-1', 'status-1', 1, 'tags-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1, 1);
INSERT INTO board_topics VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'slug-2', 'title-2', 'status-2', 2, 'tags-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2, 2);
INSERT INTO boards VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'slug-1', 'description-1', 'write_policy-1', X'01010101010101010101010101010101', 1, 1);
INSERT INTO boards VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'slug-2', 'description-2', 'write_policy-2', X'02020202020202020202020202020202', 2, 2);
INSERT INTO cache_breakpoints VALUES(X'01010101010101010101010101010101', 1, 'target_kind-1', 1, 'ttl-1', 1);
INSERT INTO cache_breakpoints VALUES(X'02020202020202020202020202020202', 2, 'target_kind-2', 2, 'ttl-2', 2);
INSERT INTO cas_reads VALUES(1, 1, X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'hash-1', 'route-1', 1);
INSERT INTO cas_reads VALUES(2, 2, X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'hash-2', 'route-2', 2);
INSERT INTO character_model_hosted_tool_domains VALUES(X'01010101010101010101010101010101', 'name-1', 'domain-1', 'rule-1');
INSERT INTO character_model_hosted_tool_domains VALUES(X'02020202020202020202020202020202', 'name-2', 'domain-2', 'rule-2');
INSERT INTO character_model_hosted_tools VALUES(X'01010101010101010101010101010101', 'name-1', 'wire_type-1', 1);
INSERT INTO character_model_hosted_tools VALUES(X'02020202020202020202020202020202', 'name-2', 'wire_type-2', 2);
INSERT INTO character_models VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'model-1', 1, 0.5, 0.5, 'effort-1', 1, 'thinking_style-1', 'decide-1', 1, 1, 'verbosity-1', 'reasoning_summary-1', 'replay_phase-1');
INSERT INTO character_models VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'model-2', 2, 0.5, 0.5, 'effort-2', 2, 'thinking_style-2', 'decide-2', 2, 2, 'verbosity-2', 'reasoning_summary-2', 'replay_phase-2');
INSERT INTO character_slots VALUES(X'01010101010101010101010101010101', 'role-1', X'01010101010101010101010101010101', 'model-1', 1, 0.5, 0.5, 'effort-1', 1, 'thinking_style-1');
INSERT INTO character_slots VALUES(X'02020202020202020202020202020202', 'role-2', X'02020202020202020202020202020202', 'model-2', 2, 0.5, 0.5, 'effort-2', 2, 'thinking_style-2');
INSERT INTO characters VALUES(X'01010101010101010101010101010101', 'name-1', 1, 1, X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', 'rc_dir-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1, X'01010101010101010101010101010101', 1);
INSERT INTO characters VALUES(X'02020202020202020202020202020202', 'name-2', 2, 2, X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', 'rc_dir-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2, X'02020202020202020202020202020202', 2);
INSERT INTO client_views VALUES('client_id-1', X'01010101010101010101010101010101', 1);
INSERT INTO client_views VALUES('client_id-2', X'02020202020202020202020202020202', 2);
INSERT INTO console_assists VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1);
INSERT INTO console_assists VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2);
INSERT INTO context_binding_activations VALUES(X'01010101010101010101010101010101', 'capability-1');
INSERT INTO context_binding_activations VALUES(X'02020202020202020202020202020202', 'capability-2');
INSERT INTO context_binding_authorities VALUES(X'01010101010101010101010101010101', 'authority-1');
INSERT INTO context_binding_authorities VALUES(X'02020202020202020202020202020202', 'authority-2');
INSERT INTO context_binding_basis VALUES(X'01010101010101010101010101010101', 'capability-1');
INSERT INTO context_binding_basis VALUES(X'02020202020202020202020202020202', 'capability-2');
INSERT INTO context_binding_facades VALUES(X'01010101010101010101010101010101', 'facade_id-1', 1);
INSERT INTO context_binding_facades VALUES(X'02020202020202020202020202020202', 'facade_id-2', 2);
INSERT INTO context_binding_instances VALUES(X'01010101010101010101010101010101', 'instance_id-1', 1);
INSERT INTO context_binding_instances VALUES(X'02020202020202020202020202020202', 'instance_id-2', 2);
INSERT INTO context_binding_names VALUES(X'01010101010101010101010101010101', 'visible_name-1', 'instance_id-1', 'original_tool-1');
INSERT INTO context_binding_names VALUES(X'02020202020202020202020202020202', 'visible_name-2', 'instance_id-2', 'original_tool-2');
INSERT INTO context_binding_revocations VALUES(X'01010101010101010101010101010101', 'capability-1');
INSERT INTO context_binding_revocations VALUES(X'02020202020202020202020202020202', 'capability-2');
INSERT INTO context_binding_tools VALUES(X'01010101010101010101010101010101', 'instance_id-1', 'original_tool-1', 1);
INSERT INTO context_binding_tools VALUES(X'02020202020202020202020202020202', 'instance_id-2', 'original_tool-2', 2);
INSERT INTO context_bindings VALUES(X'01010101010101010101010101010101', 1, 1, 1, 1);
INSERT INTO context_bindings VALUES(X'02020202020202020202020202020202', 2, 2, 2, 2);
INSERT INTO context_character_migration_report VALUES(1, 'kind-1', X'01010101010101010101010101010101', 'note-1', 1, X'01010101010101010101010101010101');
INSERT INTO context_character_migration_report VALUES(2, 'kind-2', X'02020202020202020202020202020202', 'note-2', 2, X'02020202020202020202020202020202');
INSERT INTO context_continuations VALUES(X'01010101010101010101010101010101', 1, 1, 1, 1, 1, 1, 1, X'01010101010101010101010101010101');
INSERT INTO context_continuations VALUES(X'02020202020202020202020202020202', 2, 2, 2, 2, 2, 2, 2, X'02020202020202020202020202020202');
INSERT INTO context_control_layers VALUES(X'01010101010101010101010101010101', 1, 1, 0.5);
INSERT INTO context_control_layers VALUES(X'02020202020202020202020202020202', 2, 2, 0.5);
INSERT INTO context_controls VALUES(X'01010101010101010101010101010101', 1, 'vector-1', 'op-1', 0.5);
INSERT INTO context_controls VALUES(X'02020202020202020202020202020202', 2, 'vector-2', 'op-2', 0.5);
INSERT INTO context_edges VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'metadata-1', 1);
INSERT INTO context_edges VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'metadata-2', 2);
INSERT INTO context_egress VALUES(X'01010101010101010101010101010101', 'host-1');
INSERT INTO context_egress VALUES(X'02020202020202020202020202020202', 'host-2');
INSERT INTO context_env VALUES(X'01010101010101010101010101010101', 'key-1', 'value-1');
INSERT INTO context_env VALUES(X'02020202020202020202020202020202', 'key-2', 'value-2');
INSERT INTO context_execution VALUES(X'01010101010101010101010101010101', 'provider-1', 'workspace-1', 'generation-1', 'fingerprint-1', 'rel_cwd-1');
INSERT INTO context_execution VALUES(X'02020202020202020202020202020202', 'provider-2', 'workspace-2', 'generation-2', 'fingerprint-2', 'rel_cwd-2');
INSERT INTO context_hydration VALUES(X'01010101010101010101010101010101', 'marker-1', 1);
INSERT INTO context_hydration VALUES(X'02020202020202020202020202020202', 'marker-2', 2);
INSERT INTO context_rotations VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1);
INSERT INTO context_rotations VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2);
INSERT INTO context_shadows VALUES(X'01010101010101010101010101010101', 'kind-1');
INSERT INTO context_shadows VALUES(X'02020202020202020202020202020202', 'kind-2');
INSERT INTO context_shell VALUES(X'01010101010101010101010101010101', 'cwd-1', 1);
INSERT INTO context_shell VALUES(X'02020202020202020202020202020202', 'cwd-2', 2);
INSERT INTO context_slot_hosted_tool_domains VALUES(X'01010101010101010101010101010101', 'role-1', 'name-1', 'domain-1', 'rule-1');
INSERT INTO context_slot_hosted_tool_domains VALUES(X'02020202020202020202020202020202', 'role-2', 'name-2', 'domain-2', 'rule-2');
INSERT INTO context_slot_hosted_tools VALUES(X'01010101010101010101010101010101', 'role-1', 'name-1', 'wire_type-1', 1);
INSERT INTO context_slot_hosted_tools VALUES(X'02020202020202020202020202020202', 'role-2', 'name-2', 'wire_type-2', 2);
INSERT INTO context_slots VALUES(X'01010101010101010101010101010101', 'role-1', X'01010101010101010101010101010101', 'model-1', 1, 1, 0.5, 0.5, 'effort-1', 1, 'thinking_style-1', 'decide-1', 1, 'verbosity-1', 'reasoning_summary-1', 'replay_phase-1');
INSERT INTO context_slots VALUES(X'02020202020202020202020202020202', 'role-2', X'02020202020202020202020202020202', 'model-2', 2, 2, 0.5, 0.5, 'effort-2', 2, 'thinking_style-2', 'decide-2', 2, 'verbosity-2', 'reasoning_summary-2', 'replay_phase-2');
INSERT INTO context_usage VALUES(X'01010101010101010101010101010101', 'provider-1', 'model-1', 1, 1, 1, 1, 1, 1, 1);
INSERT INTO context_usage VALUES(X'02020202020202020202020202020202', 'provider-2', 'model-2', 2, 2, 2, 2, 2, 2, 2);
INSERT INTO context_watches VALUES(1, X'01010101010101010101010101010101', 'kind-1', 'target-1', 'host_path-1', X'01010101010101010101010101010101', 1, 1, 1, 1, 1, 1, 1);
INSERT INTO context_watches VALUES(2, X'02020202020202020202020202020202', 'kind-2', 'target-2', 'host_path-2', X'02020202020202020202020202020202', 2, 2, 2, 2, 2, 2, 2);
INSERT INTO contexts VALUES(X'01010101010101010101010101010101', 'label-1', 'system_prompt-1', 'context_state-1', 1, X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'fork_kind-1', 1, 1, X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1, 1, 1, 1, 'origin_host-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'persona-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'placement-1');
INSERT INTO contexts VALUES(X'02020202020202020202020202020202', 'label-2', 'system_prompt-2', 'context_state-2', 2, X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'fork_kind-2', 2, 2, X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2, 2, 2, 2, 'origin_host-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'persona-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'placement-2');
INSERT INTO council_assessments VALUES(X'01010101010101010101010101010101', 'verdict-1', 'risk_level-1', 'user_authorization-1', 'rationale-1');
INSERT INTO council_assessments VALUES(X'02020202020202020202020202020202', 'verdict-2', 'risk_level-2', 'user_authorization-2', 'rationale-2');
INSERT INTO council_control_text VALUES(X'01010101010101010101010101010101', 1, 'location-1', 'token-1');
INSERT INTO council_control_text VALUES(X'02020202020202020202020202020202', 2, 'location-2', 'token-2');
INSERT INTO council_decisions VALUES(X'01010101010101010101010101010101', 'request_id-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'submission_digest-1', 'spec_id-1', 'spec_name-1', 'server_model-1', 'weight_hash-1', 'tokenizer_hash-1', 'template-1', 'engine-1', 'pool_method-1', 'pool_weights-1', 0.5, 0.5, 1, 1, 'outcome-1', 'miss_cause-1', 1, 0.5, 1, 1, 1, 'house_rules_head-1', 'bump_flavor-1', 'seat_bump-1', 1, 0);
INSERT INTO council_decisions VALUES(X'02020202020202020202020202020202', 'request_id-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'submission_digest-2', 'spec_id-2', 'spec_name-2', 'server_model-2', 'weight_hash-2', 'tokenizer_hash-2', 'template-2', 'engine-2', 'pool_method-2', 'pool_weights-2', 0.5, 0.5, 2, 2, 'outcome-2', 'miss_cause-2', 2, 0.5, 2, 2, 2, 'house_rules_head-2', 'bump_flavor-2', 'seat_bump-2', 2, 0);
INSERT INTO council_described VALUES(X'01010101010101010101010101010101', 1, 'question_id-1', 'body-1');
INSERT INTO council_described VALUES(X'02020202020202020202020202020202', 2, 'question_id-2', 'body-2');
INSERT INTO council_evidence VALUES(X'01010101010101010101010101010101', 'system_hash-1', 'prompt_hash-1', 'reply_hash-1', 'served_model-1');
INSERT INTO council_evidence VALUES(X'02020202020202020202020202020202', 'system_hash-2', 'prompt_hash-2', 'reply_hash-2', 'served_model-2');
INSERT INTO council_observation_options VALUES(X'01010101010101010101010101010101', 'question_id-1', 'option-1', 0.5, 0.5);
INSERT INTO council_observation_options VALUES(X'02020202020202020202020202020202', 'question_id-2', 'option-2', 0.5, 0.5);
INSERT INTO council_observation_questions VALUES(X'01010101010101010101010101010101', 'question_id-1', 0.5, 0.5);
INSERT INTO council_observation_questions VALUES(X'02020202020202020202020202020202', 'question_id-2', 0.5, 0.5);
INSERT INTO council_observations VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'reviewer_label-1', X'01010101010101010101010101010101', 'spec_name-1', 'spec_id-1', 'server_model-1', 'weight_hash-1', 'tokenizer_hash-1', 'template-1', 'engine-1', 'outcome-1', 'choice-1', 'miss_cause-1', 'snapshot-1', 'expected_head-1', 1, 1, 1);
INSERT INTO council_observations VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'reviewer_label-2', X'02020202020202020202020202020202', 'spec_name-2', 'spec_id-2', 'server_model-2', 'weight_hash-2', 'tokenizer_hash-2', 'template-2', 'engine-2', 'outcome-2', 'choice-2', 'miss_cause-2', 'snapshot-2', 'expected_head-2', 2, 2, 2);
INSERT INTO council_pooled VALUES(X'01010101010101010101010101010101', 'question_id-1', 'option-1', 0.5);
INSERT INTO council_pooled VALUES(X'02020202020202020202020202020202', 'question_id-2', 'option-2', 0.5);
INSERT INTO council_programs VALUES(X'01010101010101010101010101010101', 1, 1, 'command-1', 'language-1', 'path-1', 'sha256-1', 'imports_not_shown-1', 'unread_cause-1', X'01010101010101010101010101010101');
INSERT INTO council_programs VALUES(X'02020202020202020202020202020202', 2, 2, 'command-2', 'language-2', 'path-2', 'sha256-2', 'imports_not_shown-2', 'unread_cause-2', X'02020202020202020202020202020202');
INSERT INTO council_read_options VALUES(X'01010101010101010101010101010101', 1, 'question_id-1', 'option-1', 0.5, 0.5);
INSERT INTO council_read_options VALUES(X'02020202020202020202020202020202', 2, 'question_id-2', 'option-2', 0.5, 0.5);
INSERT INTO council_read_questions VALUES(X'01010101010101010101010101010101', 1, 'question_id-1', 0.5, 0.5);
INSERT INTO council_read_questions VALUES(X'02020202020202020202020202020202', 2, 'question_id-2', 0.5, 0.5);
INSERT INTO council_reads VALUES(X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', 'snapshot-1', 'expected_head-1', 'rendered_hash-1');
INSERT INTO council_reads VALUES(X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', 'snapshot-2', 'expected_head-2', 'rendered_hash-2');
INSERT INTO council_reviewer_skips VALUES(X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', 'character_name-1');
INSERT INTO council_reviewer_skips VALUES(X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', 'character_name-2');
INSERT INTO dirty_file_buffers VALUES('path-1', X'01010101010101010101010101010101', 1, 1);
INSERT INTO dirty_file_buffers VALUES('path-2', X'02020202020202020202020202020202', 2, 2);
INSERT INTO dismissed_held_drifts VALUES('block_id-1');
INSERT INTO dismissed_held_drifts VALUES('block_id-2');
INSERT INTO doc_snapshots VALUES(X'01010101010101010101010101010101', 1, 1, X'01010101010101010101010101010101', 1);
INSERT INTO doc_snapshots VALUES(X'02020202020202020202020202020202', 2, 2, X'02020202020202020202020202020202', 2);
INSERT INTO documents VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'doc_kind-1', 'language-1', 'path-1', 1, X'01010101010101010101010101010101', 1, 1);
INSERT INTO documents VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'doc_kind-2', 'language-2', 'path-2', 2, X'02020202020202020202020202020202', 2, 2);
INSERT INTO drift_deliveries VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1);
INSERT INTO drift_deliveries VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2);
INSERT INTO editor_recovery_files VALUES(X'01010101010101010101010101010101', 1, 'path-1', 1, 1, 1);
INSERT INTO editor_recovery_files VALUES(X'02020202020202020202020202020202', 2, 'path-2', 2, 2, 2);
INSERT INTO editor_recovery_sessions VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1, 1);
INSERT INTO editor_recovery_sessions VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2, 2);
INSERT INTO editor_registers VALUES(X'01010101010101010101010101010101', 'name-1', 'shape-1', 'text-1', 1, 1);
INSERT INTO editor_registers VALUES(X'02020202020202020202020202020202', 'name-2', 'shape-2', 'text-2', 2, 2);
INSERT INTO embedding_config VALUES(1, 1, X'01010101010101010101010101010101', 'model_id-1', 1, 1, 1, 1);
INSERT INTO embedding_config VALUES(2, 2, X'02020202020202020202020202020202', 'model_id-2', 2, 2, 2, 2);
INSERT INTO execution_notifications VALUES('kind-1', 'source_id-1', 'message-1', 'block_id-1', 'suppressed_reason-1', 1);
INSERT INTO execution_notifications VALUES('kind-2', 'source_id-2', 'message-2', 'block_id-2', 'suppressed_reason-2', 2);
INSERT INTO hook_scripts VALUES('script_id-1', 'body-1', 'description-1', 1, X'01010101010101010101010101010101', 1);
INSERT INTO hook_scripts VALUES('script_id-2', 'body-2', 'description-2', 2, X'02020202020202020202020202020202', 2);
INSERT INTO hooks VALUES('hook_id-1', 'phase-1', 1, 1, 'match_instance-1', 'match_tool-1', X'01010101010101010101010101010101', 'match_principal-1', 'action_kind-1', 'action_builtin_name-1', 'action_kaish_body-1', 'action_kaish_script_id-1', 'action_kaish_path-1', 'action_result_text-1', 1, 'action_deny_reason-1', 'action_log_target-1', 'action_log_level-1', 'action_ask_description-1', 1);
INSERT INTO hooks VALUES('hook_id-2', 'phase-2', 2, 2, 'match_instance-2', 'match_tool-2', X'02020202020202020202020202020202', 'match_principal-2', 'action_kind-2', 'action_builtin_name-2', 'action_kaish_body-2', 'action_kaish_script_id-2', 'action_kaish_path-2', 'action_result_text-2', 2, 'action_deny_reason-2', 'action_log_target-2', 'action_log_level-2', 'action_ask_description-2', 2);
INSERT INTO internal_actors VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'kind-1');
INSERT INTO internal_actors VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'kind-2');
INSERT INTO kernel VALUES(1, X'01A2B07767EF7230A760DD399E5F9542', X'5948B21120F65695A6C06C272D25FB02', NULL, 1798256945135);
INSERT INTO kernel_migrations VALUES('schema-floor-v1', 1798256945138);
INSERT INTO ledger_generation VALUES(1, 200);
INSERT INTO model_aliases VALUES('alias-1', X'01010101010101010101010101010101', 'model-1');
INSERT INTO model_aliases VALUES('alias-2', X'02020202020202020202020202020202', 'model-2');
INSERT INTO model_prices VALUES(1, 'provider-1', 'model-1', 1, 1, 1, 1, 1, 1, 'source-1', X'01010101010101010101010101010101', 1);
INSERT INTO model_prices VALUES(2, 'provider-2', 'model-2', 2, 2, 2, 2, 2, 2, 'source-2', X'02020202020202020202020202020202', 2);
INSERT INTO oplog VALUES(X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', 1);
INSERT INTO oplog VALUES(X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', 2);
INSERT INTO preset_args VALUES(X'01010101010101010101010101010101', 'verb-1', 'arg_name-1', 'arg_value-1');
INSERT INTO preset_args VALUES(X'02020202020202020202020202020202', 'verb-2', 'arg_name-2', 'arg_value-2');
INSERT INTO presets VALUES(X'01010101010101010101010101010101', 'label-1', 'description-1', 1, X'01010101010101010101010101010101');
INSERT INTO presets VALUES(X'02020202020202020202020202020202', 'label-2', 'description-2', 2, X'02020202020202020202020202020202');
INSERT INTO rc_run_scripts VALUES('run_id-1', 1, 'path-1', 'sha256-1', 1, 1, 1, 'result_json-1', 1, 'output_block_id-1');
INSERT INTO rc_run_scripts VALUES('run_id-2', 2, 'path-2', 'sha256-2', 2, 2, 2, 'result_json-2', 2, 'output_block_id-2');
INSERT INTO rc_runs VALUES('run_id-1', X'01010101010101010101010101010101', 'rc_dir-1', 'verb-1', 1, 1, 'outcome-1', 'intended_outcome-1', 1);
INSERT INTO rc_runs VALUES('run_id-2', X'02020202020202020202020202020202', 'rc_dir-2', 'verb-2', 2, 2, 'outcome-2', 'intended_outcome-2', 2);
INSERT INTO rendition_index VALUES('content_id-1', 'kind-1', 'maker-1', 'preset-1', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1);
INSERT INTO rendition_index VALUES('content_id-2', 'kind-2', 'maker-2', 'preset-2', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2);
INSERT INTO roster_activity VALUES('source-1', 'source_local_id-1', 1, 1, 1);
INSERT INTO roster_activity VALUES('source-2', 'source_local_id-2', 2, 2, 2);
INSERT INTO roster_entity VALUES('entity_kind-1', X'01010101010101010101010101010101', 'label-1', 1);
INSERT INTO roster_entity VALUES('entity_kind-2', X'02020202020202020202020202020202', 'label-2', 2);
INSERT INTO roster_presence VALUES('source-1', 'source_local_id-1', 'entity_kind-1', X'01010101010101010101010101010101', 'liveness_kind-1', 'host-1', 1, 1, 1);
INSERT INTO roster_presence VALUES('source-2', 'source_local_id-2', 'entity_kind-2', X'02020202020202020202020202020202', 'liveness_kind-2', 'host-2', 2, 2, 2);
INSERT INTO roster_status VALUES('entity_kind-1', X'01010101010101010101010101010101', 'status_text-1', 'availability-1', 1, 1);
INSERT INTO roster_status VALUES('entity_kind-2', X'02020202020202020202020202020202', 'status_text-2', 'availability-2', 2, 2);
INSERT INTO script_bodies VALUES('sha256-1', 'body-1', 1);
INSERT INTO script_bodies VALUES('sha256-2', 'body-2', 2);
INSERT INTO selection_wakes VALUES('wake_id-1', 'context_id-1', 'actor_id-1', 1, 'performer_id-1', 'requester_id-1', 1, 1, 1, 'state-1', 'message_id-1', 'block_id-1', 'turn_id-1', 'reason-1');
INSERT INTO selection_wakes VALUES('wake_id-2', 'context_id-2', 'actor_id-2', 2, 'performer_id-2', 'requester_id-2', 2, 2, 2, 'state-2', 'message_id-2', 'block_id-2', 'turn_id-2', 'reason-2');
INSERT INTO senpai_migration_report VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'note-1', X'01010101010101010101010101010101', 1);
INSERT INTO senpai_migration_report VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'note-2', X'02020202020202020202020202020202', 2);
INSERT INTO shadow_renditions VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, X'01010101010101010101010101010101', X'01010101010101010101010101010101', 1, 1, 1, 1);
INSERT INTO shadow_renditions VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, X'02020202020202020202020202020202', X'02020202020202020202020202020202', 2, 2, 2, 2);
INSERT INTO side_calls VALUES(1, X'01010101010101010101010101010101', 'role-1', 'provider-1', 'model-1', 'served_model-1', 1, 1, 1, 1, 1, 1, 1, 1);
INSERT INTO side_calls VALUES(2, X'02020202020202020202020202020202', 'role-2', 'provider-2', 'model-2', 'served_model-2', 2, 2, 2, 2, 2, 2, 2, 2);
INSERT INTO system_quiesce VALUES(1, 1, X'01010101010101010101010101010101', 'reason-1');
INSERT INTO system_quiesce VALUES(2, 2, X'02020202020202020202020202020202', 'reason-2');
INSERT INTO tool_prices VALUES(1, 'provider-1', 'tool-1', 1, 1, 'source-1', X'01010101010101010101010101010101', 1);
INSERT INTO tool_prices VALUES(2, 'provider-2', 'tool-2', 2, 2, 'source-2', X'02020202020202020202020202020202', 2);
INSERT INTO tracks VALUES('track_id-1', 1, 1, 1, 1, X'01010101010101010101010101010101', 'clock_kind-1', 1, 1, 1);
INSERT INTO tracks VALUES('track_id-2', 2, 2, 2, 2, X'02020202020202020202020202020202', 'clock_kind-2', 2, 2, 2000000);
INSERT INTO turn_tool_uses VALUES(X'01010101010101010101010101010101', 'tool-1', 1);
INSERT INTO turn_tool_uses VALUES(X'02020202020202020202020202020202', 'tool-2', 2);
INSERT INTO turns VALUES(X'01010101010101010101010101010101', X'01010101010101010101010101010101', X'01010101010101010101010101010101', 'role-1', 'provider-1', 'model-1', 1, 1, 'stop_reason-1', 1, 1, 1, 1, 1, 1, 1);
INSERT INTO turns VALUES(X'02020202020202020202020202020202', X'02020202020202020202020202020202', X'02020202020202020202020202020202', 'role-2', 'provider-2', 'model-2', 2, 2, 'stop_reason-2', 2, 2, 2, 2, 2, 2, 2);
INSERT INTO well_known_contexts VALUES('role-1', X'01010101010101010101010101010101', 1);
INSERT INTO well_known_contexts VALUES('role-2', X'02020202020202020202020202020202', 2);
INSERT INTO workspace_paths VALUES(X'01010101010101010101010101010101', 'path-1', 1, 1);
INSERT INTO workspace_paths VALUES(X'02020202020202020202020202020202', 'path-2', 2, 2);
INSERT INTO workspaces VALUES(X'01010101010101010101010101010101', 'label-1', 'description-1', 1, X'01010101010101010101010101010101', 1);
INSERT INTO workspaces VALUES(X'02020202020202020202020202020202', 'label-2', 'description-2', 2, X'02020202020202020202020202020202', 2);
CREATE TRIGGER actor_board_owner_no_character_update
BEFORE UPDATE OF owner_character ON boards
WHEN NEW.owner_character IS NOT NULL
  AND EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be character-owned'); END;
CREATE TRIGGER actor_board_owner_no_context_insert
BEFORE INSERT ON contexts
WHEN NEW.board_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be attached to a context'); END;
CREATE TRIGGER actor_board_owner_no_context_update
BEFORE UPDATE OF board_id ON contexts
WHEN NEW.board_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be attached to a context'); END;
CREATE TRIGGER actor_board_owner_not_character
BEFORE INSERT ON actor_board_owners
WHEN EXISTS (SELECT 1 FROM boards WHERE board_id = NEW.board_id AND owner_character IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be character-owned'); END;
CREATE TRIGGER actor_board_owner_not_context
BEFORE INSERT ON actor_board_owners
WHEN EXISTS (SELECT 1 FROM contexts WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be attached to a context'); END;
CREATE TRIGGER actor_board_owners_immutable_delete
BEFORE DELETE ON actor_board_owners
BEGIN SELECT RAISE(ABORT, 'actor board owners are immutable'); END;
CREATE TRIGGER actor_board_owners_immutable_update
BEFORE UPDATE ON actor_board_owners
BEGIN SELECT RAISE(ABORT, 'actor board owners are immutable'); END;
CREATE TRIGGER actor_checkpoint_fences_history
BEFORE UPDATE OF archived_at ON contexts
WHEN OLD.archived_at IS NOT NULL AND NEW.archived_at IS NULL
 AND EXISTS (SELECT 1 FROM actor_checkpoints WHERE context_id = OLD.context_id)
BEGIN SELECT RAISE(ABORT, 'a suspended actor needs a fresh context; its history stays archived'); END;
CREATE INDEX actor_context_checks ON actor_checks(context_id);
CREATE UNIQUE INDEX actor_current
    ON actor_memberships(instance_id) WHERE current = 1;
CREATE UNIQUE INDEX actor_parked ON actor_checkpoints(instance_id) WHERE state != 'resumed';
CREATE TRIGGER actor_post_authors_immutable_delete
BEFORE DELETE ON actor_post_authors
BEGIN SELECT RAISE(ABORT, 'actor post authors are immutable'); END;
CREATE TRIGGER actor_post_authors_immutable_update
BEFORE UPDATE ON actor_post_authors
BEGIN SELECT RAISE(ABORT, 'actor post authors are immutable'); END;
CREATE INDEX actor_sent_assignments ON actor_assignments(reply_to, state);
CREATE TRIGGER actor_topics_retained
BEFORE DELETE ON board_topics
WHEN EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = OLD.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board topics retain their history'); END;
CREATE INDEX actor_worker_assignments ON actor_assignments(worker, state);
CREATE TRIGGER approval_rules_reject_free_variable_allow_rules
BEFORE INSERT ON approval_rules
FOR EACH ROW WHEN NEW.allow = 1 AND COALESCE(
    (SELECT has_free_vars FROM approval_statements WHERE statement_digest = NEW.statement_digest), 1
) = 1
BEGIN
    SELECT RAISE(ABORT, 'refusing an allow-always rule: statement has a free variable, or its digest is unrecorded (guarantee 3, fail-closed)');
END;
CREATE TRIGGER approvals_decided_is_immutable
BEFORE UPDATE OF status ON approvals
FOR EACH ROW WHEN OLD.status IN ('allowed', 'denied', 'expired', 'abandoned')
BEGIN
    SELECT RAISE(ABORT, 'approval already reached a terminal status; re-deciding is refused (guarantee 6)');
END;
CREATE TRIGGER context_slot_hosted_tool_domains_never_changed_d BEFORE DELETE ON context_slot_hosted_tool_domains
BEGIN SELECT RAISE(ABORT, 'context_slot_hosted_tool_domains rows are never changed'); END;
CREATE TRIGGER context_slot_hosted_tool_domains_never_changed_u BEFORE UPDATE ON context_slot_hosted_tool_domains
BEGIN SELECT RAISE(ABORT, 'context_slot_hosted_tool_domains rows are never changed'); END;
CREATE TRIGGER context_slot_hosted_tools_never_changed_d BEFORE DELETE ON context_slot_hosted_tools
BEGIN SELECT RAISE(ABORT, 'context_slot_hosted_tools rows are never changed'); END;
CREATE TRIGGER context_slot_hosted_tools_never_changed_u BEFORE UPDATE ON context_slot_hosted_tools
BEGIN SELECT RAISE(ABORT, 'context_slot_hosted_tools rows are never changed'); END;
CREATE TRIGGER context_slots_never_changed_d
        BEFORE DELETE ON context_slots
        BEGIN SELECT RAISE(ABORT, 'context_slots rows are never changed'); END;
CREATE TRIGGER context_slots_never_changed_u
        BEFORE UPDATE ON context_slots
        BEGIN SELECT RAISE(ABORT, 'context_slots rows are never changed'); END;
CREATE TRIGGER contexts_performer_fixed
                 BEFORE UPDATE OF performer, persona ON contexts
                 WHEN OLD.performer IS NOT NULL
                   AND (NEW.performer IS NOT OLD.performer OR NEW.persona IS NOT OLD.persona)
                 BEGIN SELECT RAISE(ABORT, 'contexts.performer and persona are never changed'); END;
CREATE TRIGGER contexts_placement_fixed
        BEFORE UPDATE OF placement ON contexts
        WHEN NEW.placement IS NOT OLD.placement
          AND (OLD.placement IS NOT NULL OR OLD.performer IS NOT NULL)
        BEGIN SELECT RAISE(ABORT, 'contexts.placement is fixed when the context is made'); END;
CREATE TRIGGER contexts_senpai_required
                 BEFORE UPDATE OF senpai_ctx ON contexts
                 WHEN NEW.senpai_ctx IS NULL AND OLD.senpai_ctx IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM characters WHERE root_ctx = NEW.context_id)
                 BEGIN SELECT RAISE(ABORT, 'only a root console has no senpai'); END;
CREATE INDEX execution_notifications_pending
    ON execution_notifications(kind, source_id)
    WHERE block_id IS NULL AND suppressed_reason IS NULL;
CREATE INDEX idx_approval_ask_statements_digest
    ON approval_ask_statements(statement_digest);
CREATE INDEX idx_approval_board_posts_block
    ON approval_board_posts(block_id);
CREATE INDEX idx_approval_changes_generation ON approval_changes(generation);
CREATE INDEX idx_approval_console_proposals_assist
    ON approval_console_proposals(assist_ctx);
CREATE INDEX idx_approval_drift_blocks_block
    ON approval_drift_blocks(block_id);
CREATE INDEX idx_approval_rule_families_active
    ON approval_rule_families(family_key) WHERE revoked_at IS NULL;
CREATE INDEX idx_approval_rules_active
    ON approval_rules(statement_digest, authorized_label) WHERE revoked_at IS NULL;
CREATE INDEX idx_approvals_context_created
    ON approvals(context_id, created_at);
CREATE INDEX idx_approvals_status_created
    ON approvals(status, created_at);
CREATE INDEX idx_authority_denials_context ON authority_denials(context_id, created_at);
CREATE INDEX idx_binding_instances_lookup
    ON context_binding_instances(instance_id);
CREATE INDEX idx_binding_names_target
    ON context_binding_names(context_id, instance_id, original_tool);
CREATE INDEX idx_block_row_divergences_block
    ON block_row_divergences(document_id, principal_id, seq, field);
CREATE INDEX idx_block_row_divergences_detected
    ON block_row_divergences(detected_at);
CREATE INDEX idx_blocks_open
    ON blocks(status, document_id)
    WHERE deleted_at IS NULL AND status IN ('running', 'waiting');
CREATE INDEX idx_blocks_order
    ON blocks(document_id, order_key, principal_id, seq)
    WHERE deleted_at IS NULL;
CREATE INDEX idx_board_topics_board_recent
    ON board_topics(board_id, last_post_at DESC);
CREATE UNIQUE INDEX idx_board_topics_slug
    ON board_topics(board_id, slug)
    WHERE status != 'archived';
CREATE UNIQUE INDEX idx_boards_character_slug
    ON boards(owner_character, slug)
    WHERE owner_character IS NOT NULL AND archived_at IS NULL;
CREATE INDEX idx_cache_breakpoints_ctx
    ON cache_breakpoints(context_id);
CREATE INDEX idx_cas_reads_hash ON cas_reads(hash, id) WHERE hash IS NOT NULL;
CREATE INDEX idx_cas_reads_performer ON cas_reads(performer, id);
CREATE INDEX idx_character_models_backend ON character_models(backend_id);
CREATE INDEX idx_character_slots_backend ON character_slots(backend_id);
CREATE INDEX idx_context_watches_host_path ON context_watches(host_path);
CREATE INDEX idx_contexts_board
                 ON contexts(board_id) WHERE board_id IS NOT NULL;
CREATE UNIQUE INDEX idx_contexts_label
    ON contexts(label) WHERE label IS NOT NULL AND archived_at IS NULL;
CREATE INDEX idx_contexts_performer
                 ON contexts(performer) WHERE performer IS NOT NULL;
CREATE UNIQUE INDEX idx_contexts_pinned_slot
                 ON contexts(pinned_slot) WHERE pinned_slot IS NOT NULL AND archived_at IS NULL;
CREATE INDEX idx_contexts_senpai
                 ON contexts(senpai_ctx) WHERE senpai_ctx IS NOT NULL;
CREATE INDEX idx_contexts_workspace
    ON contexts(workspace_id) WHERE workspace_id IS NOT NULL;
CREATE INDEX idx_council_decisions_context
    ON council_decisions(context_id, created_at DESC, decision_id DESC);
CREATE INDEX idx_council_decisions_request
    ON council_decisions(request_id, created_at DESC, decision_id DESC)
    WHERE request_id IS NOT NULL;
CREATE INDEX idx_council_observations_decision
    ON council_observations(decision_id, created_at, observation_id);
CREATE INDEX idx_council_programs_program_decision
    ON council_programs(program_decision_id);
CREATE INDEX idx_ctx_egress ON context_egress(context_id);
CREATE INDEX idx_ctx_env ON context_env(context_id);
CREATE INDEX idx_documents_kind
    ON documents(doc_kind);
CREATE UNIQUE INDEX idx_documents_path
    ON documents(workspace_id, path) WHERE path IS NOT NULL;
CREATE INDEX idx_documents_workspace
    ON documents(workspace_id);
CREATE INDEX idx_edges_source ON context_edges(source_id);
CREATE INDEX idx_edges_target ON context_edges(target_id);
CREATE INDEX idx_hooks_kaish_script_id
    ON hooks(action_kaish_script_id);
CREATE INDEX idx_hooks_phase_priority
    ON hooks(phase, priority, insertion_idx);
CREATE INDEX idx_model_aliases_backend ON model_aliases(backend_id);
CREATE INDEX idx_model_prices_lookup
    ON model_prices(provider, model, effective_from, price_id);
CREATE INDEX idx_preset_args_lookup
    ON preset_args(preset_id, verb);
CREATE INDEX idx_rc_run_scripts_pending_projection
         ON rc_run_scripts(run_id, seq) WHERE result_json IS NOT NULL AND projected_at IS NULL;
CREATE INDEX idx_rc_runs_context_started
    ON rc_runs(context_id, started_at);
CREATE INDEX idx_rc_runs_unfinished_started
    ON rc_runs(started_at DESC) WHERE finished_at IS NULL;
CREATE INDEX idx_roster_presence_entity
    ON roster_presence(entity_kind, entity_id);
CREATE INDEX idx_shadow_renditions_source
    ON shadow_renditions(source_context_id, source_principal, source_seq);
CREATE INDEX idx_side_calls_context ON side_calls(context_id, started_at);
CREATE INDEX idx_tool_prices_lookup
    ON tool_prices(provider, tool, effective_from, price_id);
CREATE INDEX idx_turns_context ON turns(context_id, started_at);
CREATE INDEX idx_turns_refused ON turns(context_id) WHERE stop_reason = 'refused';
CREATE TRIGGER ledger_generation_bump_on_approval_insert
AFTER INSERT ON approvals
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_approval_update
AFTER UPDATE ON approvals
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_event_insert
AFTER INSERT ON approval_events
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_family_delete
AFTER DELETE ON approval_rule_families
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_family_insert
AFTER INSERT ON approval_rule_families
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_family_update
AFTER UPDATE ON approval_rule_families
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_rule_delete
AFTER DELETE ON approval_rules
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_rule_insert
AFTER INSERT ON approval_rules
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_rule_update
AFTER UPDATE ON approval_rules
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
END;
CREATE TRIGGER ledger_generation_bump_on_signal_insert
AFTER INSERT ON approval_signals
BEGIN
    UPDATE ledger_generation SET generation = generation + 1 WHERE id = 1;
    INSERT OR REPLACE INTO approval_changes (request_id, generation)
        SELECT NEW.request_id, generation FROM ledger_generation WHERE id = 1;
END;
CREATE TRIGGER model_prices_no_delete BEFORE DELETE ON model_prices
BEGIN SELECT RAISE(ABORT, 'model_prices is append-only: insert a later price instead'); END;
CREATE TRIGGER model_prices_no_update BEFORE UPDATE ON model_prices
BEGIN SELECT RAISE(ABORT, 'model_prices is append-only: insert a later price instead'); END;
CREATE TRIGGER roster_entity_context_must_exist
BEFORE INSERT ON roster_entity
FOR EACH ROW WHEN NEW.entity_kind = 'context' AND NOT EXISTS (
    SELECT 1 FROM contexts WHERE context_id = NEW.entity_id
)
BEGIN
    SELECT RAISE(ABORT, 'roster_entity: entity_kind=context but entity_id has no contexts row — refusing a source-asserted identity the kernel never minted');
END;
CREATE UNIQUE INDEX selection_wakes_armed ON selection_wakes(context_id) WHERE state = 'armed';
CREATE TRIGGER tool_prices_no_delete BEFORE DELETE ON tool_prices
BEGIN SELECT RAISE(ABORT, 'tool_prices is append-only: insert a later price instead'); END;
CREATE TRIGGER tool_prices_no_update BEFORE UPDATE ON tool_prices
BEGIN SELECT RAISE(ABORT, 'tool_prices is append-only: insert a later price instead'); END;
CREATE TABLE mirrored_blocks (
    context_id BLOB NOT NULL REFERENCES documents(document_id) ON DELETE CASCADE,
    step       INTEGER NOT NULL,
    part       INTEGER NOT NULL,
    block_key  TEXT NOT NULL,
    PRIMARY KEY (context_id, step, part)
);
CREATE TABLE agent_session_lru (
    enrolled_principal BLOB NOT NULL,
    owner_id           BLOB NOT NULL,
    agent              TEXT NOT NULL CHECK (agent != ''),
    session_key        TEXT NOT NULL CHECK (session_key != ''),
    context_id         BLOB NOT NULL REFERENCES contexts(context_id) ON DELETE CASCADE,
    created_at         INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    last_used_at       INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (enrolled_principal, owner_id, agent, session_key)
);
CREATE TABLE approval_admissions (
    request_id      TEXT PRIMARY KEY REFERENCES approvals(request_id) ON DELETE CASCADE,
    admission_kind  TEXT NOT NULL CHECK (admission_kind IN ('owner_user_key', 'own_context', 'enrolled_key', 'kernel_model')),
    principal_id    BLOB NOT NULL,
    performer_id    BLOB,
    key_fingerprint TEXT,
    owner_id        BLOB,
    context_id      BLOB NOT NULL,
    action_kind     TEXT NOT NULL,
    provider_id     TEXT NOT NULL DEFAULT '',
    recorded_at     INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE artifact_collection_grants (
    collection_name TEXT NOT NULL CHECK (collection_name != ''),
    principal_id    BLOB NOT NULL,
    granted_by      BLOB NOT NULL,
    granted_at      INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (collection_name, principal_id)
);
CREATE TABLE artifact_grants (
    grant_id       INTEGER PRIMARY KEY AUTOINCREMENT,
    artifact_id    TEXT NOT NULL REFERENCES artifacts(artifact_id) ON DELETE CASCADE,
    mode           TEXT NOT NULL CHECK (mode IN ('this_revision', 'follow')),
    granted_at_rev INTEGER NOT NULL CHECK (granted_at_rev >= 1),
    scope_preset   TEXT NOT NULL CHECK (scope_preset IN ('context', 'supervisor_tree', 'track', 'collection', 'house')),
    scope_target   TEXT NOT NULL DEFAULT '',
    granted_by     BLOB NOT NULL,
    granted_at     INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    revoked_at     INTEGER,
    revoked_by     BLOB
);
CREATE TABLE artifact_origins (
    artifact_id   TEXT NOT NULL,
    rev           INTEGER NOT NULL,
    actor_id      BLOB NOT NULL,
    requester_id  BLOB NOT NULL,
    context_id    BLOB,
    block_key     TEXT,
    turn_id       TEXT,
    tool_call_key TEXT,
    source_kind   TEXT NOT NULL CHECK (source_kind IN ('put', 'update', 'restore', 'import', 'kaishd')),
    source_path   TEXT,
    created_at    INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (artifact_id, rev),
    FOREIGN KEY (artifact_id, rev) REFERENCES artifact_revisions(artifact_id, rev) ON DELETE CASCADE
);
CREATE TABLE artifact_pins (
    pin_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    artifact_id TEXT NOT NULL REFERENCES artifacts(artifact_id) ON DELETE CASCADE,
    rev         INTEGER CHECK (rev IS NULL OR rev >= 1),
    pin_kind    TEXT NOT NULL CHECK (pin_kind IN ('keep', 'ask', 'evidence')),
    reason      TEXT,
    ask_id      TEXT,
    pinned_by   BLOB NOT NULL,
    pinned_at   INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    expires_at  INTEGER,
    released_at INTEGER,
    released_by BLOB
);
CREATE TABLE artifact_revisions (
    artifact_id       TEXT NOT NULL REFERENCES artifacts(artifact_id) ON DELETE CASCADE,
    rev               INTEGER NOT NULL CHECK (rev >= 1),
    content_hash      TEXT NOT NULL CHECK (content_hash != ''),
    mime_type         TEXT NOT NULL CHECK (mime_type != ''),
    size_bytes        INTEGER NOT NULL CHECK (size_bytes >= 0),
    note              TEXT,
    base_rev          INTEGER CHECK (base_rev IS NULL OR base_rev >= 1),
    restored_from_rev INTEGER CHECK (restored_from_rev IS NULL OR restored_from_rev >= 1),
    request_key       TEXT,
    created_by        BLOB NOT NULL,
    created_context   BLOB,
    created_at        INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    PRIMARY KEY (artifact_id, rev)
);
CREATE TABLE artifacts (
    artifact_id     TEXT PRIMARY KEY CHECK (artifact_id != ''),
    subject         TEXT NOT NULL CHECK (subject != ''),
    filename        TEXT,
    retention_class TEXT NOT NULL DEFAULT 'session_work'
                    CHECK (retention_class IN ('ephemeral_spill', 'session_work', 'pinned_evidence', 'library')),
    owner_principal BLOB NOT NULL,
    owner_context   BLOB,
    current_rev     INTEGER NOT NULL DEFAULT 0 CHECK (current_rev >= 0),
    created_at      INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER)),
    updated_at      INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE TABLE cas_reads_hourly (
    hour_start_ms INTEGER NOT NULL,
    performer     BLOB NOT NULL,
    route         TEXT NOT NULL CHECK (route != ''),
    allowed       INTEGER NOT NULL CHECK (allowed IN (0, 1)),
    read_count    INTEGER NOT NULL CHECK (read_count >= 1),
    PRIMARY KEY (hour_start_ms, performer, route, allowed)
) WITHOUT ROWID;
CREATE TABLE isolated_contexts (
    context_id BLOB PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    owner_id   BLOB NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (CAST((unixepoch('subsec') * 1000) AS INTEGER))
);
CREATE INDEX idx_agent_session_lru_recent
    ON agent_session_lru(enrolled_principal, owner_id, last_used_at ASC);
CREATE INDEX idx_artifact_grants_artifact
    ON artifact_grants(artifact_id) WHERE revoked_at IS NULL;
CREATE INDEX idx_artifact_grants_scope
    ON artifact_grants(scope_preset, scope_target) WHERE revoked_at IS NULL;
CREATE INDEX idx_artifact_pins_active
    ON artifact_pins(artifact_id) WHERE released_at IS NULL;
CREATE INDEX idx_artifact_revisions_hash
    ON artifact_revisions(content_hash);
CREATE UNIQUE INDEX idx_artifact_revisions_idempotency
    ON artifact_revisions(artifact_id, created_by, request_key)
    WHERE request_key IS NOT NULL;
CREATE INDEX idx_artifacts_owner_context
    ON artifacts(owner_context) WHERE owner_context IS NOT NULL;
CREATE INDEX idx_artifacts_owner_principal
    ON artifacts(owner_principal);
CREATE INDEX idx_cas_reads_read_at ON cas_reads(read_at);
CREATE TRIGGER council_decisions_advisory_check_insert
         BEFORE INSERT ON council_decisions
         WHEN NEW.advisory NOT IN (0, 1)
         BEGIN
             SELECT RAISE(ABORT, 'council_decisions.advisory must be 0 or 1');
         END;
CREATE TRIGGER council_decisions_advisory_check_update
         BEFORE UPDATE OF advisory ON council_decisions
         WHEN NEW.advisory NOT IN (0, 1)
         BEGIN
             SELECT RAISE(ABORT, 'council_decisions.advisory must be 0 or 1');
         END;
CREATE TABLE workspace_projects (
    workspace_id     BLOB NOT NULL PRIMARY KEY REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    revision         INTEGER NOT NULL CHECK (revision > 0),
    export_revision  INTEGER NOT NULL DEFAULT 1 CHECK (export_revision BETWEEN 1 AND revision),
    fingerprint      TEXT,
    export           TEXT,
    generation       TEXT,
    accepted_root    TEXT,
    accepted_profile TEXT,
    start_rel_cwd    TEXT NOT NULL DEFAULT '',
    defaults_json    TEXT NOT NULL DEFAULT '{}',
    CHECK ((fingerprint IS NULL AND export IS NULL AND generation IS NULL
            AND accepted_root IS NULL AND accepted_profile IS NULL AND start_rel_cwd = '')
        OR (coalesce(fingerprint, '') <> '' AND coalesce(export, '') <> ''
            AND coalesce(generation, '') <> '' AND coalesce(accepted_root, '') <> ''
            AND coalesce(accepted_profile, '') IN ('read_only', 'exec')))
);
CREATE TABLE workspace_project_use (
    workspace_id BLOB NOT NULL REFERENCES workspace_projects(workspace_id),
    lineage_root BLOB NOT NULL REFERENCES characters(principal_id),
    performer    BLOB NOT NULL REFERENCES characters(principal_id),
    operations   INTEGER NOT NULL CHECK (operations BETWEEN 0 AND 7),
    grant_id     BLOB NOT NULL UNIQUE CHECK (length(grant_id) = 16),
    PRIMARY KEY (lineage_root, performer, workspace_id)
);
CREATE TABLE workspace_project_place (
    workspace_id BLOB NOT NULL REFERENCES workspace_projects(workspace_id),
    lineage_root BLOB NOT NULL REFERENCES characters(principal_id),
    placer       BLOB NOT NULL REFERENCES characters(principal_id),
    worker       BLOB NOT NULL REFERENCES characters(principal_id),
    PRIMARY KEY (lineage_root, placer, worker, workspace_id)
);
CREATE TABLE context_project (
    context_id            BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id) ON DELETE CASCADE,
    workspace_id          BLOB NOT NULL REFERENCES workspace_projects(workspace_id),
    admitted_revision     INTEGER NOT NULL CHECK (admitted_revision > 0),
    admitted_grant_id     BLOB NOT NULL CHECK (length(admitted_grant_id) = 16),
    admitted_lineage_root BLOB NOT NULL REFERENCES characters(principal_id),
    admitted_by           BLOB NOT NULL REFERENCES characters(principal_id),
    pending_create        INTEGER NOT NULL DEFAULT 0 CHECK (pending_create IN (0, 1)),
    defaults_json         TEXT NOT NULL DEFAULT '{}'
);
PRAGMA ignore_check_constraints = OFF;
PRAGMA foreign_keys = ON;
CREATE INDEX idx_context_project_grant ON context_project(admitted_grant_id);

-- Only a new generation of the same export can change its root or profile.
-- A change of destination invalidates all earlier admissions, even if a
-- later edit restores the original destination.
CREATE TRIGGER workspace_project_revision
BEFORE UPDATE ON workspace_projects
WHEN NEW.workspace_id IS NOT OLD.workspace_id OR NEW.revision <= OLD.revision
  OR NEW.export_revision < OLD.export_revision
  OR CASE WHEN NEW.fingerprint IS NOT OLD.fingerprint OR NEW.export IS NOT OLD.export
                OR NEW.generation IS NOT OLD.generation
          THEN NEW.export_revision <> NEW.revision
          ELSE NEW.accepted_root IS NOT OLD.accepted_root OR NEW.accepted_profile IS NOT OLD.accepted_profile
     END
BEGIN
    SELECT RAISE(ABORT, 'project changes require a new revision and export changes require a new generation');
END;

CREATE TRIGGER workspace_project_grant_immutable
BEFORE UPDATE ON workspace_project_use
BEGIN
    SELECT RAISE(ABORT, 'revoke the project grant and issue a new one');
END;
CREATE TRIGGER workspace_project_grant_fresh
BEFORE INSERT ON workspace_project_use
WHEN EXISTS (SELECT 1 FROM context_project WHERE admitted_grant_id = NEW.grant_id)
BEGIN
    SELECT RAISE(ABORT, 'project grant ID already used for admission');
END;
