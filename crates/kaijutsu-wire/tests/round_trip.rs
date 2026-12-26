//! What the server writes, the client reads: every field, through the one pair
//! of conversions both use.

use capnp::message::Builder;
use kaijutsu_types::{
    BlockId, BlockKind, BlockMetadata, BlockSnapshot, ContentType, ContextId, DriftKind,
    ErrorCategory, ErrorPayload, ErrorSeverity, ErrorSpan, LogLevel, NotificationKind,
    NotificationPayload, OutputData, OutputEntryType, OutputNode, PrincipalId, ProvenanceTag,
    ResourcePayload, Role, Status, StyleAttrs, StyleColor, StyleSpan, TaskStatus, Tick, ToolKind,
    TrackId,
};
use kaijutsu_wire::kaijutsu_capnp::{block_metadata, block_snapshot};
use kaijutsu_wire::{
    parse_block_metadata, parse_block_snapshot, set_block_metadata, set_block_snapshot,
};

fn id(seq: u64) -> BlockId {
    BlockId::new(ContextId::new(), PrincipalId::new(), seq)
}

fn round_trip(snapshot: &BlockSnapshot) -> BlockSnapshot {
    let mut message = Builder::new_default();
    set_block_snapshot(&mut message.init_root::<block_snapshot::Builder>(), snapshot);
    let reader = message
        .get_root_as_reader::<block_snapshot::Reader>()
        .unwrap();
    parse_block_snapshot(&reader).unwrap()
}

fn output() -> OutputData {
    let child = OutputNode::new("child")
        .with_entry_type(OutputEntryType::Symlink)
        .with_text("");
    let node = OutputNode::new("row")
        .with_entry_type(OutputEntryType::Executable)
        .with_cells(vec!["a".into(), "b".into()])
        .with_children(vec![child]);
    OutputData::nodes(vec![node])
        .with_headers(vec!["name".into()])
        .with_rich_json(serde_json::json!({"k": [1, 2]}))
}

/// A snapshot with every field set away from its default. A literal, so a new
/// field has to be named here before this file compiles.
fn full() -> BlockSnapshot {
    BlockSnapshot {
        id: id(1),
        parent_id: Some(id(2)),
        role: Role::Tool,
        status: Status::Waiting,
        kind: BlockKind::ToolResult,
        content: "body".into(),
        collapsed: true,
        ephemeral: true,
        excluded: true,
        turn_scoped: true,
        created_at: 17,
        tool_kind: Some(ToolKind::Hosted),
        tool_name: Some("read".into()),
        tool_input: Some("{}".into()),
        tool_use_id: Some("toolu_1".into()),
        tool_call_id: Some(id(3)),
        exit_code: Some(-2),
        is_error: true,
        stderr: Some("warning".into()),
        signature: Some("sig".into()),
        output: Some(output()),
        source_context: Some(ContextId::new()),
        source_model: Some("mock".into()),
        drift_kind: Some(DriftKind::Distill),
        file_path: Some("/work/a.rs".into()),
        error: Some(ErrorPayload {
            category: ErrorCategory::Parse,
            severity: ErrorSeverity::Fatal,
            code: Some("x.y".into()),
            detail: Some("detail".into()),
            span: Some(ErrorSpan { line: 1, column: 2, length: 3 }),
            source_kind: Some(BlockKind::File),
        }),
        notification: Some(NotificationPayload {
            instance: "builtin.x".into(),
            kind: NotificationKind::Coalesced,
            level: Some(LogLevel::Warn),
            tools: vec!["a".into(), "b".into()],
            count: Some(4),
            detail: Some("more".into()),
        }),
        resource: Some(ResourcePayload {
            instance: "srv".into(),
            uri: "file:///work/a".into(),
            mime_type: Some("text/plain".into()),
            size: Some(9),
            text: Some("text".into()),
            blob_base64: Some("YmxvYg==".into()),
            parent_resource_block_id: Some(id(4)),
        }),
        task_status: TaskStatus::Done,
        content_type: ContentType::Diff,
        order_key: Some("a0".into()),
        tick: Some(Tick::new(-7)),
        track: Some(TrackId::new("bass").unwrap()),
        updated_at: 23,
        style_spans: vec![
            StyleSpan {
                start: 0,
                end: 2,
                fg: Some(StyleColor::Indexed(9)),
                bg: Some(StyleColor::Rgb(1, 2, 3)),
                attrs: StyleAttrs::BOLD,
            },
            StyleSpan { start: 2, end: 4, fg: None, bg: None, attrs: StyleAttrs(0x8000) },
        ],
        provenance: Some(ProvenanceTag { transform: "ansi-strip".into(), version: 3 }),
        edited_since_ingest: true,
        summary: Some("short".into()),
        edge_block: Some(id(5)),
        edge_shown: Some(12),
        input_source: Some("android-speech".into()),
        model_content: Some("sent".into()),
        shell_envelope: Some("{}".into()),
        provider_payload: Some("{}".into()),
    }
}

/// The fields the schema has no place for.
fn without_unsent_fields(mut snapshot: BlockSnapshot) -> BlockSnapshot {
    snapshot.order_key = None;
    snapshot.updated_at = 0;
    snapshot.turn_scoped = false;
    snapshot.edited_since_ingest = false;
    snapshot.model_content = None;
    snapshot.shell_envelope = None;
    snapshot.provider_payload = None;
    snapshot
}

#[test]
fn every_sent_field_survives() {
    let sent = full();
    assert_eq!(round_trip(&sent), without_unsent_fields(sent));
}

#[test]
fn unset_fields_stay_unset() {
    let mut sent = full();
    sent.parent_id = None;
    sent.role = Role::User;
    sent.status = Status::Pending;
    sent.kind = BlockKind::Text;
    sent.content = String::new();
    sent.collapsed = false;
    sent.ephemeral = false;
    sent.excluded = false;
    sent.created_at = 0;
    sent.tool_kind = None;
    sent.tool_name = None;
    sent.tool_input = None;
    sent.tool_use_id = None;
    sent.tool_call_id = None;
    sent.exit_code = None;
    sent.is_error = false;
    sent.stderr = None;
    sent.signature = None;
    sent.output = None;
    sent.source_context = None;
    sent.source_model = None;
    sent.drift_kind = None;
    sent.file_path = None;
    sent.error = None;
    sent.notification = None;
    sent.resource = None;
    sent.task_status = TaskStatus::default();
    sent.content_type = ContentType::Plain;
    sent.tick = None;
    sent.track = None;
    sent.style_spans = Vec::new();
    sent.provenance = None;
    sent.summary = None;
    sent.edge_block = None;
    sent.edge_shown = None;
    sent.input_source = None;
    assert_eq!(round_trip(&sent), without_unsent_fields(sent));
}

/// Task status travels as text, so no enum conversion covers it.
#[test]
fn every_task_status_survives() {
    for status in [TaskStatus::Open, TaskStatus::InProgress, TaskStatus::Done, TaskStatus::Cancelled] {
        let mut sent = full();
        sent.task_status = status;
        assert_eq!(round_trip(&sent).task_status, status);
    }
}

/// Where an empty string is meaningful, a `has` flag or the pointer carries it.
#[test]
fn empty_values_with_a_presence_flag_survive() {
    let mut sent = full();
    sent.stderr = Some(String::new());
    sent.signature = Some(String::new());
    sent.exit_code = Some(0);
    sent.edge_shown = Some(0);
    sent.output = Some(OutputData::new());
    let resource = sent.resource.as_mut().unwrap();
    resource.mime_type = Some(String::new());
    resource.text = Some(String::new());
    resource.size = Some(0);
    assert_eq!(round_trip(&sent), without_unsent_fields(sent));
}

/// The row anchor of structured output has no wire field.
#[test]
fn an_output_row_loses_its_line_anchor() {
    let mut sent = full();
    sent.output = Some(OutputData::nodes(vec![
        OutputNode::new("row").at_line(3).with_hash("abcd"),
    ]));
    let read = round_trip(&sent).output.unwrap();
    assert_eq!((read.root[0].line, read.root[0].hash.clone()), (None, None));
}

#[test]
fn block_metadata_survives() {
    let full = BlockMetadata {
        exit_code: Some(3),
        is_error: true,
        content_type: ContentType::Markdown,
        ephemeral: true,
        tool_use_id: Some("toolu_1".into()),
        stderr: Some(String::new()),
        task_status: TaskStatus::Done,
        summary: Some("short".into()),
    };
    let unset = BlockMetadata {
        exit_code: None,
        is_error: false,
        content_type: ContentType::Plain,
        ephemeral: false,
        tool_use_id: None,
        stderr: None,
        task_status: TaskStatus::default(),
        summary: None,
    };
    for sent in [full, unset] {
        let mut message = Builder::new_default();
        set_block_metadata(message.init_root::<block_metadata::Builder>(), &sent);
        let reader = message
            .get_root_as_reader::<block_metadata::Reader>()
            .unwrap();
        assert_eq!(parse_block_metadata(&id(1), reader).unwrap(), sent);
    }
}
