//! Test fixtures shared by the kernel_db tests.

use super::*;

#[cfg(test)]
pub(super) fn make_context_row(label: Option<&str>) -> ContextRow {
    ContextRow {
        context_id: ContextId::new(),
        label: label.map(String::from),
        system_prompt: None,
        context_state: ContextState::Live,
        created_at: now_millis(),
        created_by: PrincipalId::new(),
        forked_from: None,
        fork_kind: None,
        archived_at: None,
        workspace_id: None,
        preset_id: None,
        concluded_at: None,
        last_activity_at: None,
        promoted_at: None,
        pinned_slot: None,
        demoted_at: None,
        paused_at: None,
        origin_host: None,
        performer: None, supervisor_ctx: None, persona: None, board_id: None,
    }
}

/// Insert both a document row and context row for a context.
/// Tests need this because contexts FK to documents.
#[cfg(test)]
pub(super) fn insert_context_with_doc(db: &KernelDb, row: &ContextRow, ws_id: WorkspaceId) {
    db.insert_document(&DocumentRow {
        document_id: row.context_id,
        workspace_id: ws_id,
        doc_kind: DocKind::Conversation,
        language: None,
        path: None,
        created_at: row.created_at,
        created_by: row.created_by,
    })
    .unwrap();
    db.insert_context(row).unwrap();
}

/// Set up a test DB with the default workspace. Returns its WorkspaceId.
#[cfg(test)]
pub(super) fn setup_test_db(db: &KernelDb) -> WorkspaceId {
    db.get_or_create_default_workspace(PrincipalId::system())
        .unwrap()
}

#[cfg(test)]
pub(super) fn make_edge(source: ContextId, target: ContextId) -> ContextEdgeRow {
    ContextEdgeRow {
        edge_id: uuid::Uuid::now_v7(),
        source_id: source,
        target_id: target,
        metadata: None,
        created_at: now_millis(),
    }
}

pub(super) fn insert_test_preset(db: &KernelDb, label: &str) -> PresetId {
    let pid = PresetId::new();
    db.insert_preset(&PresetRow {
        preset_id: pid,
        label: label.into(),
        description: None,
        created_at: now_millis(),
        created_by: PrincipalId::new(),
    })
    .unwrap();
    pid
}

/// A character sheet plus the three ids a walk test needs.
pub(super) fn seed_characters(db: &KernelDb, names: &[&str]) -> Vec<PrincipalId> {
    names.iter().map(|name| {
        let principal_id = PrincipalId::new();
        db.insert_character(&CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id, name: (*name).to_string(), created_at: 0,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        principal_id
    }).collect()
}

/// Insert `ctx` under `senpai` (`None` = a top), played by `holder`.
pub(super) fn supervisor_ctx_row(
    db: &KernelDb,
    ws_id: WorkspaceId,
    label: &str,
    supervisor: Option<&ContextRow>,
    holder: Option<PrincipalId>,
) -> ContextRow {
    let mut row = make_context_row(Some(label));
    insert_context_with_doc(db, &row, ws_id);
    if let Some(holder) = holder {
        db.update_performer(row.context_id, Some(holder)).unwrap();
    }
    if let Some(supervisor) = supervisor {
        db.set_context_supervisor(row.context_id, Some(supervisor.context_id)).unwrap();
    }
    row.performer = holder;
    row
}

pub(super) fn turn_start(ctx: ContextId) -> TurnStart {
    TurnStart {
        turn_id: TurnId::new(),
        context_id: ctx,
        performer: PrincipalId::new(),
        role: "coder".into(),
        provider: "anthropic".into(),
        model: "claude-haiku-5-5".into(),
        started_at: 1_000,
    }
}

pub(super) fn binding_with(
    instances: &[&str],
    names: &[(&str, &str, &str)], // (visible, instance, original)
) -> ContextToolBinding {
    let mut b = ContextToolBinding::new();
    b.allowed_instances = instances.iter().map(|s| InstanceId::new(*s)).collect();
    for (visible, inst, tool) in names {
        b.name_map
            .insert((*visible).into(), (InstanceId::new(*inst), (*tool).into()));
    }
    b
}

pub(super) fn minimal_hook_row(id: &str, phase: &str, priority: i32) -> HookRow {
    HookRow {
        hook_id: id.into(),
        phase: phase.into(),
        priority,
        match_instance: None,
        match_tool: None,
        match_context: None,
        match_principal: None,
        action_kind: "log".into(),
        action_builtin_name: None,
        action_kaish_body: None,
        action_kaish_script_id: None,
        action_kaish_path: None,
        action_result_text: None,
        action_is_error: None,
        action_deny_reason: None,
        action_log_target: Some("kaijutsu::hooks".into()),
        action_log_level: Some("info".into()),
        action_ask_description: None,
    }
}

pub(super) fn make_track(track_id: &str, period_ms: u64) -> PersistedTrack {
    PersistedTrack {
        track_id: track_id.to_string(),
        period_ms,
        beats_per_phrase: 16,
        playhead_tick: None,
        playing: false,
        score_context_id: None,
        clock_kind: "system".to_string(),
    }
}

pub(super) fn make_attachment(track_id: &str, context_id: ContextId) -> PersistedAttachment {
    PersistedAttachment {
        track_id: track_id.to_string(),
        context_id,
        wakeup_every: 1,
        rotate_every_phrases: None,
        ooda_armed: false,
    }
}
