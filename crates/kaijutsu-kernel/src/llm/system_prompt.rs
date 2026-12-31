//! Per-call system-prompt assembly.
//!
//! A context's rc directory chooses its system instructions through `.kai` scripts.
//! `build_system_prompt` joins their persisted sections and appends a
//! structured per-call situational addendum. The kernel supplies facts; it
//! does not prepend a mandatory instruction body.

use kaijutsu_types::{BlockKind, BlockSnapshot, ContextId, ContextState, PrincipalId, Role, Status};

/// A character fact included in a model's runtime situation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterIdentity {
    pub principal_id: PrincipalId,
    pub name: String,
}

/// The supervisor of a context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorFact {
    /// The supervisor context's short id.
    pub id: String,
    /// The supervisor context's label; `None` when it has none.
    pub context: Option<String>,
    /// The character the supervisor context runs.
    pub character: String,
}

/// The supervisor fact for `context_id`, read from its row. A context with no
/// performer or no supervisor (a root console) has no supervisor fact. A missing row
/// is an error, never an absent fact.
pub(crate) fn supervisor_fact(
    db: &crate::kernel_db::KernelDb,
    context_id: ContextId,
) -> Result<Option<SupervisorFact>, String> {
    let Some(row) = db.context_character(context_id).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let supervisor = match row.supervisor_ctx {
        Some(supervisor) => {
            let context = db.get_context(supervisor).map_err(|e| e.to_string())?
                .ok_or_else(|| format!("supervisor context {} has no row", supervisor.short()))?;
            // A supervisor with no performer is answered for by the performer above it.
            let holder = match context.performer {
                Some(performer) => performer,
                None => db.supervisor_holder(supervisor).map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("supervisor {} has no performer on its supervisor chain", supervisor.short()))?.1,
            };
            Some(SupervisorFact {
                id: supervisor.short(),
                context: context.label,
                character: db.name_for(holder),
            })
        }
        None => None,
    };
    Ok(supervisor)
}

/// The worker's project at turn start, without defaults or grant identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFact {
    pub label: String,
    pub status: &'static str,
    pub access: &'static str,
    pub profile: Option<&'static str>,
    pub cwd: Option<String>,
    pub rel_cwd: Option<String>,
}

/// A turn reads as its performer. A preview reads as its caller, even when
/// that caller knows the exact id of another worker.
pub(crate) fn project_fact(
    db: &crate::kernel_db::KernelDb,
    execution: &crate::execution::Registry,
    target: ContextId,
    viewer: Option<ContextId>,
    actor: PrincipalId,
) -> crate::kernel_db::KernelDbResult<Option<ProjectFact>> {
    let project = match db.project_access(target) {
        Ok(Some(project)) => project,
        Ok(None) | Err(crate::kernel_db::KernelDbError::Validation(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    if db.visible_workspace(project.workspace_id, viewer, actor)?.is_none() {
        return Ok(None);
    }
    let label = db.get_workspace(project.workspace_id)?
        .ok_or_else(|| crate::kernel_db::KernelDbError::Corrupt("missing project workspace".into()))?.label;
    let pin = project.pinned_export.as_ref();
    let live = pin.and_then(|pin| pin.online(execution));
    let summary = crate::kj::workspace::ProjectSummary::new(&label, project.operations, pin, live.is_some());
    let (cwd, rel_cwd) = match (live, db.execution_rel_cwd(target)?) {
        (Some(info), Some(rel)) if rel.is_empty() => (Some(info.workspace_root), None),
        (Some(info), Some(rel)) => (Some(format!("{}/{rel}", info.workspace_root.trim_end_matches('/'))), None),
        (_, rel) => (None, rel),
    };
    Ok(Some(ProjectFact {
        access: summary.access, status: summary.status, profile: summary.profile, label, cwd, rel_cwd,
    }))
}

/// A bound instance named in `<loadable-tools>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadableInstance {
    pub instance: String,
    /// The `description` `mcp.toml` gives an external server. Never text a
    /// server supplies.
    pub description: Option<String>,
}

/// Read the instruction sections currently stored in a context.
pub fn read_system_prompt_sections(
    documents: &crate::block_store::BlockStore,
    context_id: ContextId,
) -> crate::block_store::BlockStoreResult<Vec<String>> {
    documents.block_snapshots(context_id)
        .map(|blocks| extract_system_prompt_sections(&blocks))
}

/// Per-call facts the system prompt should surface.
///
/// All fields are optional — emit only the addendum sections we have
/// data for. Pure data so the assembly can run anywhere (server hot path,
/// tests, etc.) without dragging the kernel's `Arc<RwLock<...>>` graph.
#[derive(Debug, Clone, Default)]
pub struct SituationalContext {
    pub context_id: Option<ContextId>,
    pub context_label: Option<String>,
    pub context_state: Option<ContextState>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The character performing this turn.
    pub performer: Option<CharacterIdentity>,
    /// The context this one answers to. Who reviews the performer's asks
    /// follows from it (`kj context info` prints the climb).
    pub supervisor: Option<SupervisorFact>,
    pub project: Option<ProjectFact>,
    /// The instances to search with `kj tool search`, from
    /// `Kernel::loadable_tools`. Sorted: this text is in the cached prefix.
    pub loadable_tools: Vec<LoadableInstance>,
}

impl SituationalContext {
    /// True if no situational data is populated — caller can short-circuit.
    pub fn is_empty(&self) -> bool {
        self.context_id.is_none()
            && self.context_label.is_none()
            && self.context_state.is_none()
            && self.provider.is_none()
            && self.model.is_none()
            && self.performer.is_none()
            && self.supervisor.is_none()
            && self.project.is_none()
            && self.loadable_tools.is_empty()
    }
}

/// Join `rc_sections` (`(Role::System, BlockKind::Text)` blocks) and append a `<situation>` XML block.
pub fn build_system_prompt(situational: &SituationalContext, rc_sections: &[String]) -> String {
    if situational.is_empty() && rc_sections.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(256);
    for section in rc_sections {
        let trimmed = section.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(trimmed);
    }

    if situational.is_empty() {
        return out;
    }

    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("<situation>\n");

    if situational.context_id.is_some()
        || situational.context_label.is_some()
        || situational.context_state.is_some()
    {
        out.push_str("  <context");
        if let Some(id) = situational.context_id {
            out.push_str(&format!(" id=\"{}\"", id.short()));
        }
        if let Some(ref label) = situational.context_label {
            out.push_str(&format!(" label=\"{}\"", xml_escape(label)));
        }
        if let Some(state) = situational.context_state {
            out.push_str(&format!(" state=\"{}\"", state_to_str(state)));
        }
        out.push_str("/>\n");
    }

    if situational.provider.is_some() || situational.model.is_some() {
        out.push_str("  <model");
        if let Some(ref p) = situational.provider {
            out.push_str(&format!(" provider=\"{}\"", xml_escape(p)));
        }
        if let Some(ref m) = situational.model {
            out.push_str(&format!(" name=\"{}\"", xml_escape(m)));
        }
        out.push_str("/>\n");
    }

    if let Some(performer) = &situational.performer {
        out.push_str(&format!(
            "  <performer id=\"{}\" name=\"{}\"/>\n",
            performer.principal_id,
            xml_escape(&performer.name)
        ));
    }

    if let Some(supervisor) = &situational.supervisor {
        out.push_str(&format!("  <supervisor id=\"{}\"", xml_escape(&supervisor.id)));
        if let Some(context) = &supervisor.context {
            out.push_str(&format!(" context=\"{}\"", xml_escape(context)));
        }
        out.push_str(&format!(" character=\"{}\"/>\n", xml_escape(&supervisor.character)));
    }

    if let Some(project) = &situational.project {
        out.push_str(&format!("  <project label=\"{}\" status=\"{}\" access=\"{}\"",
            one_line(&project.label), one_line(project.status), one_line(project.access)));
        for (name, value) in [("profile", project.profile), ("cwd", project.cwd.as_deref()), ("rel_cwd", project.rel_cwd.as_deref())] {
            if let Some(value) = value {
                out.push_str(&format!(" {name}=\"{}\"", one_line(value)));
            }
        }
        out.push_str("/>\n");
    }

    if !situational.loadable_tools.is_empty() {
        let instances: Vec<String> = situational.loadable_tools.iter().map(|found| {
            match &found.description {
                Some(description) => format!("{} ({})", one_line(&found.instance), one_line(description)),
                None => one_line(&found.instance),
            }
        }).collect();
        out.push_str(&format!(
            "  <loadable-tools find=\"kj tool search\">{}</loadable-tools>\n",
            instances.join(", ")
        ));
    }

    out.push_str("</situation>\n");
    out
}

/// Pull the content of `(Role::System, BlockKind::Text)` blocks that should
/// contribute to the system prompt. Filters mirror `hydrate_from_blocks`:
/// skip ephemeral / draft / excluded / empty blocks.
///
/// The result feeds `build_system_prompt`'s `rc_sections` parameter. Rc
/// scripts author these blocks through `kj block create`; any other producer
/// of system instructions uses the same block shape.
pub fn extract_system_prompt_sections(blocks: &[BlockSnapshot]) -> Vec<String> {
    blocks
        .iter()
        .filter(|block| is_system_prompt_section(block))
        .map(|b| b.content.clone())
        .collect()
}

/// Whether a persisted block contributes an rc instruction section.
///
/// This predicate is shared with compacting so live assembly, preview, and
/// retained context admit the same instruction blocks.
pub(crate) fn is_system_prompt_section(block: &BlockSnapshot) -> bool {
    block.role == Role::System
        && block.kind == BlockKind::Text
        && !block.ephemeral
        && !block.excluded
        && block.status != Status::Draft
        && !block.content.is_empty()
}

fn state_to_str(state: ContextState) -> &'static str {
    // Delegates to the canonical mapping so a new lifecycle value can't drift
    // out of sync with the system prompt.
    state.as_str()
}

/// [`xml_escape`] with control characters and line separators written out,
/// for text that must not end its line.
fn one_line(s: &str) -> String {
    xml_escape(s)
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockId, BlockSnapshotBuilder, ContextId, PrincipalId};

    fn snap(role: Role, kind: BlockKind, content: &str) -> BlockSnapshot {
        BlockSnapshotBuilder::new(
            BlockId::new(ContextId::new(), PrincipalId::new(), 0),
            kind,
        )
        .role(role)
        .content(content)
        .build()
    }

    #[test]
    fn empty_situational_and_sections_yields_no_prompt() {
        let out = build_system_prompt(&SituationalContext::default(), &[]);
        assert!(out.is_empty());
    }

    #[test]
    fn system_prompt_read_distinguishes_missing_from_empty_document() {
        let documents = crate::block_store::BlockStore::new(PrincipalId::new());
        let context_id = ContextId::new();
        assert!(read_system_prompt_sections(&documents, context_id).is_err(),
            "a failed read must not become an empty instruction set");
        documents.create_document(context_id, crate::DocKind::Conversation, None).unwrap();
        assert!(read_system_prompt_sections(&documents, context_id).unwrap().is_empty(),
            "an existing context can deliberately have no instruction sections");
    }

    #[test]
    fn system_prompt_read_observes_instruction_edits_and_exclusions() {
        let documents = crate::block_store::BlockStore::new(PrincipalId::new());
        let context_id = ContextId::new();
        documents.create_document(context_id, crate::DocKind::Conversation, None).unwrap();
        let id = documents.insert_block(context_id, None, None, Role::System,
            BlockKind::Text, "first", Status::Done, kaijutsu_types::ContentType::Plain).unwrap();
        assert_eq!(read_system_prompt_sections(&documents, context_id).unwrap(), vec!["first"]);
        documents.edit_text(context_id, &id, 0, "second", 5).unwrap();
        assert_eq!(read_system_prompt_sections(&documents, context_id).unwrap(), vec!["second"]);
        documents.set_excluded(context_id, &id, true).unwrap();
        assert!(read_system_prompt_sections(&documents, context_id).unwrap().is_empty());
    }

    #[test]
    fn label_state_and_provider_appear_in_addendum_and_tools_do_not() {
        let situational = SituationalContext {
            context_id: Some(ContextId::new()),
            context_label: Some("planning".to_string()),
            context_state: Some(ContextState::Live),
            provider: Some("anthropic".to_string()),
            model: Some("claude-haiku-4-5".to_string()),
            performer: None,
            supervisor: None,
            project: None,
            loadable_tools: Vec::new(),
        };
        let out = build_system_prompt(&situational, &[]);
        assert!(out.contains("<situation>"));
        assert!(out.contains("label=\"planning\""));
        assert!(out.contains("state=\"live\""));
        assert!(out.contains("provider=\"anthropic\""));
        assert!(out.contains("name=\"claude-haiku-4-5\""));
        assert!(!out.contains("<tools"), "the tools array carries the roster; the situation does not repeat it");
    }

    #[test]
    fn performer_and_supervisor_are_distinct_runtime_facts() {
        let performer = CharacterIdentity { principal_id: PrincipalId::new(), name: "coder <one>".into() };
        let supervisor = SupervisorFact { id: "ab12".into(), context: Some("lead \"seat\"".into()), character: "lead & two".into() };
        let prompt = build_system_prompt(
            &SituationalContext {
                model: Some("test-model".into()),
                performer: Some(performer.clone()),
                supervisor: Some(supervisor),
                ..Default::default()
            },
            &[],
        );
        assert!(prompt.contains(&format!("<performer id=\"{}\" name=\"coder &lt;one&gt;\"/>", performer.principal_id)));
        assert!(!prompt.contains("<character "), "performer is named once: {prompt}");
        assert!(
            prompt.contains("<supervisor id=\"ab12\" context=\"lead &quot;seat&quot;\" character=\"lead &amp; two\"/>"),
            "{prompt}"
        );
        let unlabeled = build_system_prompt(
            &SituationalContext {
                supervisor: Some(SupervisorFact { id: "cd34".into(), context: None, character: "lead".into() }),
                ..Default::default()
            },
            &[],
        );
        assert!(unlabeled.contains("<supervisor id=\"cd34\" character=\"lead\"/>"), "{unlabeled}");
        let top = build_system_prompt(
            &SituationalContext {
                performer: Some(CharacterIdentity { principal_id: PrincipalId::new(), name: "ann".into() }),
                ..Default::default()
            },
            &[],
        );
        assert!(top.contains("name=\"ann\"/>") && !top.contains("<supervisor"), "{top}");
    }

    #[test]
    fn xml_escape_keeps_addendum_well_formed() {
        let situational = SituationalContext {
            context_label: Some("a < b & \"q\"".to_string()),
            ..Default::default()
        };
        let out = build_system_prompt(&situational, &[]);
        assert!(out.contains("&lt;"));
        assert!(out.contains("&amp;"));
        assert!(out.contains("&quot;"));
        assert!(!out.contains("\"a <"), "raw < must be escaped, got: {out}");
    }

    #[test]
    fn only_populated_fields_render_addendum_sections() {
        // Only model+provider populated — no context, no tools sections.
        let situational = SituationalContext {
            provider: Some("anthropic".to_string()),
            model: Some("claude-haiku-4-5".to_string()),
            ..Default::default()
        };
        let out = build_system_prompt(&situational, &[]);
        assert!(out.contains("<model"));
        assert!(!out.contains("<context"), "no context fields → no <context> section");
    }

    #[test]
    fn situation_without_sections_has_no_leading_blank_lines() {
        let situational = SituationalContext {
            model: Some("test-model".to_string()),
            ..Default::default()
        };
        let out = build_system_prompt(&situational, &[]);
        assert!(out.starts_with("<situation>\n"));
    }

    /// Persisted system-text instructions precede the runtime situation facts.
    #[test]
    fn rc_instruction_content_reaches_system_prompt() {
        let blocks = vec![
            snap(Role::System, BlockKind::Text, "You are a focused planner."),
            snap(Role::User, BlockKind::Text, "user msg, must not leak"),
            snap(Role::Model, BlockKind::Text, "assistant msg, must not leak"),
        ];

        let sections = extract_system_prompt_sections(&blocks);
        assert_eq!(
            sections,
            vec!["You are a focused planner.".to_string()],
            "extractor must pick (System, Text) only, got: {sections:?}"
        );

        let situational = SituationalContext {
            model: Some("test-model".to_string()),
            ..Default::default()
        };
        let prompt = build_system_prompt(&situational, &sections);

        assert!(
            prompt.contains("You are a focused planner."),
            "rc section content must appear in prompt; got:\n{prompt}"
        );
        assert!(
            !prompt.contains("user msg"),
            "User text must not appear in system prompt; got:\n{prompt}"
        );
        assert!(
            !prompt.contains("assistant msg"),
            "Model text must not appear in system prompt; got:\n{prompt}"
        );

        let rc_pos = prompt.find("You are a focused planner.").expect("rc present");
        let situation_pos = prompt.find("<situation>").expect("situation present");
        assert!(
            rc_pos < situation_pos,
            "expected rc → situation order; got rc={rc_pos}, situation={situation_pos}\nfull:\n{prompt}"
        );
    }

    #[test]
    fn extractor_skips_ephemeral_excluded_and_empty() {
        let mut ephemeral = snap(Role::System, BlockKind::Text, "ephemeral");
        ephemeral.ephemeral = true;
        let mut excluded = snap(Role::System, BlockKind::Text, "excluded");
        excluded.excluded = true;
        let empty = snap(Role::System, BlockKind::Text, "");

        let blocks = vec![
            ephemeral,
            excluded,
            empty,
            snap(Role::System, BlockKind::Text, "keeper"),
        ];

        let sections = extract_system_prompt_sections(&blocks);
        assert_eq!(sections, vec!["keeper".to_string()]);
    }

    #[test]
    fn extractor_skips_draft_system_text() {
        let mut draft = snap(Role::System, BlockKind::Text, "unfinished instruction");
        draft.status = Status::Draft;

        let sections = extract_system_prompt_sections(&[
            draft,
            snap(Role::System, BlockKind::Text, "accepted instruction"),
        ]);
        assert_eq!(sections, vec!["accepted instruction".to_string()]);
    }

    #[test]
    fn extractor_skips_non_text_system_blocks() {
        // System+Notification, System+Resource, System+Drift, etc. have
        // dedicated hydrate arms; they're not system-prompt material.
        let blocks = vec![
            snap(Role::System, BlockKind::Notification, "notif body"),
            snap(Role::System, BlockKind::Resource, "resource body"),
            snap(Role::System, BlockKind::Drift, "drift body"),
            snap(Role::System, BlockKind::Error, "error body"),
            snap(Role::System, BlockKind::Text, "keeper"),
        ];
        let sections = extract_system_prompt_sections(&blocks);
        assert_eq!(sections, vec!["keeper".to_string()]);
    }

    #[test]
    fn rc_sections_alone_without_situational_still_render() {
        // A context with rc sections but no situational data should still get
        // its selected material.
        let sections = vec!["mode: planner".to_string()];
        let out = build_system_prompt(&SituationalContext::default(), &sections);
        assert!(out.contains("mode: planner"));
        assert!(!out.contains("<situation>"));
    }

    #[test]
    fn rc_sections_are_trimmed_and_blanks_skipped() {
        let sections = vec![
            "  leading and trailing whitespace  \n".to_string(),
            "".to_string(),
            "   ".to_string(),
            "second section".to_string(),
        ];
        let out = build_system_prompt(&SituationalContext::default(), &sections);
        // Blank sections shouldn't leave double-blank gaps.
        assert!(out.contains("leading and trailing whitespace"));
        assert!(out.contains("second section"));
        assert!(!out.contains("\n\n\n\n"), "no triple-blank gaps; got:\n{out}");
    }

    #[tokio::test]
    async fn project_reviewer_situation_names_label_location_access_and_profile() {
        use crate::kj::test_helpers::{
            caller_with_context, character_row, performer_caller, register_context, root_character, s, test_dispatcher,
        };
        use crate::kj::KjResult;

        let d = test_dispatcher().await;
        let root = root_character(&d);
        let performer = PrincipalId::new();
        let console = register_context(&d, Some("project-owner"), None, root);
        let ctx = register_context(&d, Some("project-worker"), Some(console), performer);
        let (info, jobs) = d.kernel().execution().register(
            "prompt-fixture".into(),
            kaijutsu_types::kaishd::Hello {
                protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
                provider: "prompt-fixture".into(),
                workspace: "files".into(),
                workspace_root: "/work/export".into(),
                generation: "one".into(),
                boot_id: [1u8; 16],
                conn_seq: 1,
                profile: kaijutsu_types::kaishd::Profile::Exec,
                max_concurrent_ops: 4,
                confinement_backend: "fixture".into(),
                label: None,
            },
        ).await.unwrap();
        {
            let mut db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("coder".into()),
                ..character_row(performer, "project-coder")
            }).unwrap();
            db.assign_test_review(console, Some(root), None).unwrap();
            db.write_context_character(ctx, performer, Some(console), None).unwrap();
            db.insert_execution_binding(ctx, &info.binding).unwrap();
            db.set_execution_rel_cwd(ctx, "checkout").unwrap();
            let project = kaijutsu_types::WorkspaceId::new();
            db.insert_workspace(&crate::kernel_db::WorkspaceRow {
                workspace_id: project,
                label: "project-files".into(),
                description: None,
                created_at: 0,
                created_by: root,
                archived_at: None,
            }).unwrap();
            let grant_id = uuid::Uuid::new_v4();
            let sql = db.conn_for_test_mut();
            sql.execute(
                "INSERT INTO workspace_projects
                 (workspace_id, revision, fingerprint, export, generation, accepted_root, accepted_profile, start_rel_cwd, defaults_json)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, 'exec', 'checkout', '{\"MODE\":\"project-default\"}')",
                rusqlite::params![
                    project.as_bytes().as_slice(), &info.binding.fingerprint,
                    &info.binding.workspace, &info.binding.generation, "/work/export",
                ],
            ).unwrap();
            sql.execute(
                "INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
                 VALUES (?1, ?2, ?3, 1, ?4)",
                rusqlite::params![
                    project.as_bytes().as_slice(), root.as_bytes().as_slice(),
                    performer.as_bytes().as_slice(), grant_id.as_bytes().as_slice(),
                ],
            ).unwrap();
            sql.execute(
                "INSERT INTO context_project
                 (context_id, workspace_id, admitted_revision, admitted_grant_id, admitted_lineage_root, admitted_by, defaults_json)
                 VALUES (?1, ?2, 1, ?3, ?4, ?4, '{\"MODE\":\"project-default\"}')",
                rusqlite::params![
                    ctx.as_bytes().as_slice(), project.as_bytes().as_slice(),
                    grant_id.as_bytes().as_slice(), root.as_bytes().as_slice(),
                ],
            ).unwrap();
        }
        d.block_store().create_document(ctx, crate::DocKind::Conversation, None).unwrap();
        let prompt = [s("context"), s("prompt")];
        let situation_of = |result: KjResult| {
            let KjResult::Ok { data: Some(data), .. } = &result else {
                panic!("prompt carries data: {result:?}");
            };
            data["situation"].as_str().expect("situation string").to_owned()
        };
        let caller = performer_caller(&d, ctx);
        let situation = situation_of(d.dispatch(&prompt, &caller).await);
        assert!(situation.contains("<project"), "situation names the project: {situation}");
        for needle in [
            "label=\"project-files\"",
            "status=\"available\"",
            "access=\"read_only\"",
            "profile=\"exec\"",
            "/work/export/checkout",
        ] {
            assert!(situation.contains(needle), "situation missing {needle:?}:\n{situation}");
        }
        assert!(
            !situation.to_lowercase().contains("writable"),
            "read-only reviewer on Exec must not be told writable: {situation}"
        );
        assert!(!situation.contains("project-default"));
        // Addressing the same context is not proof that the caller performs it.
        let hidden = situation_of(d.dispatch(&prompt, &caller_with_context(ctx)).await);
        assert!(!hidden.contains("<project") && !hidden.contains("/work/export"), "{hidden}");
        drop(jobs);
        let offline = situation_of(d.dispatch(&prompt, &caller).await);
        assert!(offline.contains("status=\"unavailable\"") && offline.contains("rel_cwd=\"checkout\""), "{offline}");
        assert!(!offline.contains("/work/export"), "{offline}");
        d.kernel_db().lock().conn_for_test_mut().execute("DELETE FROM workspace_project_use", []).unwrap();
        let revoked = situation_of(d.dispatch(&prompt, &caller).await);
        assert!(!revoked.contains("<project") && !revoked.contains("project-files"), "{revoked}");
    }
}
