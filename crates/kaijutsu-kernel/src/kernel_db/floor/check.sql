-- The shape of a `kernel.db` at the schema floor: one row per thing that
-- keeps a database below it, none when its shape passes.
--
-- This file and the marker row are the whole definition. The kernel runs it
-- before it opens a database for writing (`floor.rs`), and
-- `contrib/check-schema-floor.sh` runs the same text read-only. A migration
-- that lands below the floor adds what it creates to `required_columns` and
-- what it removes to the `legacy_*` lists.
WITH
legacy_tables(t) AS (VALUES
    ('casts'), ('cast_slots'), ('context_characters'), ('judge_shadows'), ('council_voice_skips'),
    ('approval_identity_config'), ('approval_reviewer_delegations'),
    ('approval_reviewer_delegation_events'), ('llm_defaults')
),
legacy_columns(t, c) AS (VALUES
    ('contexts', 'provider'), ('contexts', 'model'), ('contexts', 'played_by'), ('contexts', 'cast_id'),
    ('contexts', 'reviewer_id'), ('contexts', 'director_id'), ('contexts', 'context_type'),
    ('contexts', 'consent_mode'),
    ('characters', 'accountable_to'), ('characters', 'context_type'), ('characters', 'cast_id'),
    ('characters', 'default_cast_id'),
    ('presets', 'provider'), ('presets', 'model'), ('presets', 'cast_id'), ('presets', 'system_prompt'),
    ('presets', 'consent_mode'),
    ('doc_snapshots', 'content'), ('context_edges', 'kind'),
    ('embedding_config', 'backend'), ('embedding_config', 'endpoint'), ('embedding_config', 'model_dir'),
    ('rc_runs', 'context_type'), ('council_decisions', 'seat_head'),
    ('council_observations', 'seat_label'), ('council_observations', 'seat_context_id'),
    ('council_observations', 'voice_label'), ('council_observations', 'voice_context_id'),
    ('council_reads', 'rendered_sha256')
),
required_columns(t, c) AS (VALUES
    ('backend_models', 'effort'), ('backend_models', 'embedding_profile'), ('backend_models', 'max_tokens'),
    ('backend_models', 'temperature'), ('backend_models', 'thinking_budget'),
    ('backend_models', 'thinking_style'), ('backend_models', 'top_p'),
    ('backends', 'idle_timeout_secs'), ('backends', 'max_concurrent'),
    ('block_row_divergences', 'last_seen_at'), ('block_row_divergences', 'seen_count'),
    ('character_models', 'context_cap'), ('character_models', 'decide'), ('character_models', 'preview_kib'),
    ('character_models', 'reasoning_summary'), ('character_models', 'replay_phase'),
    ('character_models', 'verbosity'),
    ('characters', 'accepts_pings'), ('characters', 'authority_latched'), ('characters', 'console_ctx'),
    ('characters', 'guardian_id'), ('characters', 'handoff_ctx'), ('characters', 'mcp_hub_ctx'),
    ('characters', 'rc_dir'), ('characters', 'reads_cas'), ('characters', 'root'), ('characters', 'root_ctx'),
    ('context_character_migration_report', 'principal_id'),
    ('context_continuations', 'interrupted_at'), ('context_continuations', 'interrupted_by'),
    ('context_continuations', 'invalidated_through'), ('context_continuations', 'last_request_at'),
    ('context_slots', 'decide'), ('context_slots', 'preview_kib'), ('context_slots', 'reasoning_summary'),
    ('context_slots', 'replay_phase'), ('context_slots', 'verbosity'),
    ('context_usage', 'cache_ttl_secs'),
    ('contexts', 'board_id'), ('contexts', 'concluded_at'), ('contexts', 'demoted_at'),
    ('contexts', 'guardian_id'), ('contexts', 'last_activity_at'), ('contexts', 'origin_host'),
    ('contexts', 'paused_at'), ('contexts', 'performer'), ('contexts', 'persona'), ('contexts', 'placement'),
    ('contexts', 'promoted_at'), ('contexts', 'senpai_ctx'),
    ('documents', 'rows_written'), ('documents', 'version'),
    ('embedding_config', 'backend_id'),
    ('hooks', 'action_ask_description'), ('hooks', 'action_kaish_path'),
    ('tracks', 'autostart'), ('tracks', 'clock_kind'), ('tracks', 'deleted_at'), ('tracks', 'period_ns'),
    ('tracks', 'score_context_id'),
    ('turns', 'cache_write_1h_tokens'),
    ('approval_events', 'from_reviewer'), ('approval_events', 'to_reviewer'),
    ('approval_pair_handoffs', 'abandoned_reason'),
    ('approval_rule_families', 'actor_id'), ('approval_rules', 'actor_id'),
    ('approvals', 'actor_id'), ('approvals', 'command_block_id'), ('approvals', 'continuation_epoch'),
    ('approvals', 'cwd'), ('approvals', 'exec_source'), ('approvals', 'exec_stdin'),
    ('approvals', 'output_block_id'), ('approvals', 'pair_owner'), ('approvals', 'reviewer_id'),
    ('council_decisions', 'bump_flavor'), ('council_decisions', 'house_rules_head'),
    ('council_decisions', 'seat_bump'),
    ('council_evidence', 'served_model'),
    ('council_observations', 'reviewer_context_id'), ('council_observations', 'reviewer_label'),
    ('council_reads', 'rendered_hash'),
    ('rc_run_scripts', 'output_block_id'), ('rc_run_scripts', 'projected_at'), ('rc_run_scripts', 'result_json'),
    ('rc_runs', 'intended_outcome'), ('rc_runs', 'rc_dir'), ('rc_runs', 'script_count')
),
-- Value-enum CHECK constraints that had to be dropped by rebuilding the table.
legacy_checks(t, s) AS (VALUES
    ('backends', 'CHECK (kind IN ('),
    ('roster_entity', 'CHECK (entity_kind IN ('),
    ('roster_presence', 'CHECK (liveness_kind IN ('),
    ('roster_activity', 'CHECK (live IN ('),
    ('roster_status', 'CHECK (availability IN ('),
    ('approval_statements', 'CHECK (has_free_vars IN ('),
    ('approval_statement_commands', 'CHECK (backgrounded IN ('),
    ('approval_statement_args', 'CHECK (value_kind IN ('),
    ('approval_statement_redirects', 'CHECK (value_kind IN ('),
    ('approval_statement_vars', 'CHECK (binding IN ('),
    ('rc_runs', 'CHECK (outcome IS NULL OR outcome IN ('),
    ('approvals', 'CHECK (origin IN ('),
    ('approval_signals', 'CHECK (source_kind IN ('),
    ('approval_events', 'CHECK (kind IN ('),
    ('approval_rules', 'CHECK (scope IN (')
)
SELECT 'the old table ' || t || ' is still there' FROM legacy_tables
 WHERE EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = t)
UNION ALL
SELECT 'the old column ' || l.t || '.' || l.c || ' is still there' FROM legacy_columns AS l
 WHERE EXISTS (SELECT 1 FROM pragma_table_info(l.t) WHERE name = l.c)
UNION ALL
SELECT 'the column ' || r.t || '.' || r.c || ' is missing' FROM required_columns AS r
 WHERE EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = r.t)
   AND NOT EXISTS (SELECT 1 FROM pragma_table_info(r.t) WHERE name = r.c)
UNION ALL
SELECT 'the table ' || l.t || ' still has an old CHECK constraint' FROM legacy_checks AS l
 WHERE EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = l.t AND instr(sql, l.s) > 0);
