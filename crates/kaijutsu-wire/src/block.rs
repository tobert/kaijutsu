//! Block ids, snapshots and metadata on the wire.
//!
//! An optional field whose enum value this build does not know is logged and
//! dropped. An unknown `kind`, `role` or `status` is an error, and so is a
//! present text field that cannot be read.

use kaijutsu_types::{
    BlockId, BlockKind, BlockMetadata, BlockSnapshot, BlockSnapshotBuilder, ContentType, ContextId,
    ErrorCategory, ErrorPayload, ErrorSeverity, ErrorSpan, LogLevel, NotificationKind,
    NotificationPayload, PrincipalId, ProvenanceTag, ResourcePayload, Role, Status, StyleAttrs,
    StyleColor, StyleSpan, TaskStatus, Tick, TrackId,
};

use crate::kaijutsu_capnp as wire;
use crate::{DecodeError, parse_output_data, set_output_data};

/// Write a block id into its builder.
pub fn set_block_id(builder: &mut wire::block_id::Builder, id: &BlockId) {
    builder.set_context_id(id.context_id.as_bytes());
    builder.set_principal_id(id.principal_id.as_bytes());
    builder.set_seq(id.seq);
}

/// Read a block id.
pub fn parse_block_id(
    reader: &wire::block_id::Reader<'_>,
) -> Result<BlockId, DecodeError> {
    let context_id = ContextId::try_from_slice(reader.get_context_id()?)
        .ok_or_else(|| DecodeError::Corrupt("invalid context_id in BlockId".into()))?;
    let principal_id = PrincipalId::try_from_slice(reader.get_principal_id()?)
        .ok_or_else(|| DecodeError::Corrupt("invalid principal_id in BlockId".into()))?;
    Ok(BlockId::new(context_id, principal_id, reader.get_seq()))
}

/// Wire `(kind, value)` color pair -> [`StyleColor`] (0 = none, 1 = indexed, 2 = rgb).
fn style_color_from_wire(kind: u8, value: u32) -> Option<StyleColor> {
    match kind {
        0 => None,
        1 => match u8::try_from(value) {
            Ok(slot) => Some(StyleColor::Indexed(slot)),
            Err(_) => {
                log::warn!("parse_style_spans: indexed color {value} out of palette range");
                None
            }
        },
        2 => Some(StyleColor::Rgb(
            ((value >> 16) & 0xFF) as u8,
            ((value >> 8) & 0xFF) as u8,
            (value & 0xFF) as u8,
        )),
        other => {
            log::warn!("parse_style_spans: unknown color kind {other} on wire");
            None
        }
    }
}

/// Decode a `List(StyleSpan)`. Shared by snapshot decode and change-feed `spansChanged`.
pub fn parse_style_spans(
    list: capnp::struct_list::Reader<'_, wire::style_span::Owned>,
) -> Vec<StyleSpan> {
    list.iter()
        .map(|s| StyleSpan {
            start: s.get_start(),
            end: s.get_end(),
            fg: style_color_from_wire(s.get_fg_kind(), s.get_fg_value()),
            bg: style_color_from_wire(s.get_bg_kind(), s.get_bg_value()),
            // Unknown attribute bits from a newer writer round-trip as-is:
            // the field is a raw u16 on both sides on purpose.
            attrs: StyleAttrs(s.get_attrs()),
        })
        .collect()
}

/// Decode the provenance pair. Empty transform = no tag (the same
/// "empty = unset" convention as content_type/task_status).
pub fn parse_provenance(
    transform: &str,
    version: u32,
) -> Option<ProvenanceTag> {
    (!transform.is_empty()).then(|| ProvenanceTag {
        transform: transform.to_string(),
        version,
    })
}

/// A snapshot's text field, or an error naming it. A field that cannot be read
/// is corrupt, which is different from absent.
fn wire_text<'a>(
    id: &BlockId,
    field: &str,
    value: capnp::Result<capnp::text::Reader<'a>>,
) -> Result<&'a str, DecodeError> {
    let corrupt = |e: String| DecodeError::Corrupt(format!("block {id:?}: corrupt {field}: {e}"));
    value
        .map_err(|e| corrupt(e.to_string()))?
        .to_str()
        .map_err(|e| corrupt(e.to_string()))
}

/// An enum in an optional field. A value outside this build's schema comes from
/// a newer kernel; the field is dropped and logged so the block, and the feed
/// carrying it, stay usable. `kind`, `role` and `status` have no such way out
/// and stay errors.
fn known<T>(id: &BlockId, field: &str, value: Result<T, capnp::NotInSchema>) -> Option<T> {
    match value {
        Ok(value) => Some(value),
        Err(e) => {
            log::warn!("block {id:?}: dropping {field}: unknown enumerant {}", e.0);
            None
        }
    }
}

/// Read a block snapshot. `order_key`, `updated_at`, `turn_scoped`,
/// `edited_since_ingest`, `model_content`, `shell_envelope` and
/// `provider_payload` are not on the wire and come back as their defaults.
pub fn parse_block_snapshot(
    reader: &wire::block_snapshot::Reader<'_>,
) -> Result<BlockSnapshot, DecodeError> {
    // Parse block ID
    let id = parse_block_id(&reader.get_id()?)?;

    let kind: BlockKind = reader.get_kind()?.into();

    let mut builder = BlockSnapshotBuilder::new(id, kind);

    // Parse parent_id if present
    if reader.get_has_parent_id() {
        builder = builder.parent_id(parse_block_id(&reader.get_parent_id()?)?);
    }

    let role: Role = reader.get_role()?.into();
    builder = builder.role(role);

    let status: Status = reader.get_status()?.into();
    builder = builder.status(status);

    // Content
    builder = builder.content(reader.get_content()?.to_str()?);
    builder = builder.collapsed(reader.get_collapsed());

    // Propagate wire `created_at` verbatim (including 0) rather than defaulting to `now_millis()`.
    builder = builder.created_at(reader.get_created_at());

    // Tool-specific fields
    if reader.has_tool_name() {
        let name = wire_text(&id, "toolName", reader.get_tool_name())?;
        if !name.is_empty() {
            builder = builder.tool_name(name);
        }
    }

    if reader.has_tool_input() {
        let input = wire_text(&id, "toolInput", reader.get_tool_input())?;
        if !input.is_empty() {
            builder = builder.tool_input(input);
        }
    }

    if reader.has_tool_call_id() {
        builder = builder.tool_call_id(parse_block_id(&reader.get_tool_call_id()?)?);
    }

    if reader.get_has_exit_code() {
        builder = builder.exit_code(reader.get_exit_code());
    }

    if reader.get_is_error() {
        builder = builder.is_error(true);
    }

    if reader.get_has_stderr() {
        builder = builder.stderr(wire_text(&id, "stderr", reader.get_stderr())?);
    }

    if reader.get_has_signature() {
        builder = builder.signature(wire_text(&id, "signature", reader.get_signature())?);
    }

    // Pointer presence distinguishes absent output from an explicitly empty
    // result. Preserve rich-JSON-only output and report malformed payloads.
    if reader.has_output_data() {
        builder = builder.output(parse_output_data(reader.get_output_data()?)?);
    }

    // Drift-specific fields — source_context is now binary Data (16-byte ContextId)
    let source_data = reader.get_source_context()?;
    if !source_data.is_empty() {
        let ctx = ContextId::try_from_slice(source_data).ok_or_else(|| {
            DecodeError::Corrupt(format!(
                "block {id:?}: corrupt sourceContext: expected 16 bytes, got {}",
                source_data.len()
            ))
        })?;
        if !ctx.is_nil() {
            builder = builder.source_context(ctx);
        }
    }

    if reader.has_source_model() {
        let s = wire_text(&id, "sourceModel", reader.get_source_model())?;
        if !s.is_empty() {
            builder = builder.source_model(s);
        }
    }

    // DriftKind — wire is now an enum, not a string
    if reader.get_has_drift_kind()
        && let Some(dk) = known(&id, "driftKind", reader.get_drift_kind())
    {
        builder = builder.drift_kind(dk.into());
    }

    // ToolKind — wire enum
    if reader.get_has_tool_kind()
        && let Some(tk) = known(&id, "toolKind", reader.get_tool_kind())
    {
        builder = builder.tool_kind(tk.into());
    }

    // tool_use_id (LLM-assigned tool invocation ID)
    if reader.has_tool_use_id() {
        let s = wire_text(&id, "toolUseId", reader.get_tool_use_id())?;
        if !s.is_empty() {
            builder = builder.tool_use_id(s);
        }
    }

    // File path (for BlockKind::File blocks)
    if reader.has_file_path() {
        let s = wire_text(&id, "filePath", reader.get_file_path())?;
        if !s.is_empty() {
            builder = builder.file_path(s);
        }
    }

    // Content type hint (MIME type)
    if reader.has_content_type() {
        let s = wire_text(&id, "contentType", reader.get_content_type())?;
        if !s.is_empty() {
            builder = builder.content_type(ContentType::from_mime(s));
        }
    }

    // Task lifecycle status (BlockKind::Task; "" falls back to the builder's
    // default Open, same "empty = default" convention as content_type)
    if reader.has_task_status() {
        let s = wire_text(&id, "taskStatus", reader.get_task_status())?;
        match TaskStatus::from_str(s) {
            Some(status) => builder = builder.task_status(status),
            None if s.is_empty() => {}
            None => log::warn!("block {id:?}: dropping taskStatus: unknown value {s:?}"),
        }
    }

    // Kernel-derived summary (Thinking blocks; "" means none, same
    // "empty = unset" convention as content_type/task_status)
    if reader.has_summary() {
        let s = wire_text(&id, "summary", reader.get_summary())?;
        if !s.is_empty() {
            builder = builder.summary(s);
        }
    }

    // Submit-time edge, set on user blocks promoted from a draft.
    if reader.get_has_edge_block_id() {
        builder = builder.edge_block(parse_block_id(&reader.get_edge_block_id()?)?);
    }
    if reader.get_has_edge_shown() {
        builder = builder.edge_shown(reader.get_edge_shown());
    }
    if reader.has_input_source() {
        let s = wire_text(&id, "inputSource", reader.get_input_source())?;
        if !s.is_empty() {
            builder = builder.input_source(s);
        }
    }

    if reader.has_style_spans() {
        let spans = parse_style_spans(reader.get_style_spans()?);
        if !spans.is_empty() {
            builder = builder.style_spans(spans);
        }
    }
    if reader.has_provenance_transform() {
        let s = wire_text(&id, "provenanceTransform", reader.get_provenance_transform())?;
        if let Some(tag) = parse_provenance(s, reader.get_provenance_version()) {
            builder = builder.provenance(tag);
        }
    }

    if reader.get_ephemeral() {
        builder = builder.ephemeral(true);
    }

    if reader.get_excluded() {
        builder = builder.excluded(true);
    }

    if reader.get_has_tick() {
        builder = builder.tick(Tick::new(reader.get_tick()));
    }

    if reader.get_has_track() {
        let s = wire_text(&id, "track", reader.get_track())?;
        match TrackId::new(s) {
            Ok(track) => builder = builder.track(track),
            Err(e) => log::warn!("parse_block_snapshot: invalid track {s:?} on wire: {e}"),
        }
    }

    // Error payload (for Error blocks)
    if reader.get_has_error_payload() {
        let ep = reader.get_error_payload()?;
        let category = known(&id, "errorPayload.category", ep.get_category()).map(ErrorCategory::from);
        let severity = known(&id, "errorPayload.severity", ep.get_severity()).map(ErrorSeverity::from);
        let code = Some(wire_text(&id, "errorPayload.code", ep.get_code())?)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let detail = Some(wire_text(&id, "errorPayload.detail", ep.get_detail())?)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let span = if ep.get_has_span() {
            Some(ErrorSpan {
                line: ep.get_span_line(),
                column: ep.get_span_column(),
                length: ep.get_span_length(),
            })
        } else {
            None
        };
        let source_kind = if ep.get_has_source_kind() {
            known(&id, "errorPayload.sourceKind", ep.get_source_kind()).map(BlockKind::from)
        } else {
            None
        };
        if let (Some(category), Some(severity)) = (category, severity) {
            builder = builder.error_payload(ErrorPayload {
                category,
                severity,
                code,
                detail,
                span,
                source_kind,
            });
        }
    }

    // Notification payload (for Notification blocks)
    if reader.get_has_notification_payload() {
        let np = reader.get_notification_payload()?;
        let instance = wire_text(&id, "notificationPayload.instance", np.get_instance())?.to_string();
        let kind = known(&id, "notificationPayload.kind", np.get_kind()).map(NotificationKind::from);
        let level = if np.get_has_level() {
            known(&id, "notificationPayload.level", np.get_level()).map(LogLevel::from)
        } else {
            None
        };
        let list = np.get_tools()?;
        let mut tools = Vec::with_capacity(list.len() as usize);
        for tool in list.iter() {
            tools.push(wire_text(&id, "notificationPayload.tools", tool)?.to_string());
        }
        let count = if np.get_has_count() {
            Some(np.get_count() as usize)
        } else {
            None
        };
        let detail = Some(wire_text(&id, "notificationPayload.detail", np.get_detail())?)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if let Some(kind) = kind {
            builder = builder.notification_payload(NotificationPayload {
                instance,
                kind,
                level,
                tools,
                count,
                detail,
            });
        }
    }

    // Resource payload (for Resource blocks)
    if reader.get_has_resource_payload() {
        let rp = reader.get_resource_payload()?;
        let instance = wire_text(&id, "resourcePayload.instance", rp.get_instance())?.to_string();
        let uri = wire_text(&id, "resourcePayload.uri", rp.get_uri())?.to_string();
        let mime_type = if rp.get_has_mime_type() {
            Some(wire_text(&id, "resourcePayload.mimeType", rp.get_mime_type())?.to_string())
        } else {
            None
        };
        let size = if rp.get_has_size() {
            Some(rp.get_size())
        } else {
            None
        };
        let text = if rp.get_has_text() {
            Some(wire_text(&id, "resourcePayload.text", rp.get_text())?.to_string())
        } else {
            None
        };
        let blob_base64 = if rp.get_has_blob() {
            Some(wire_text(&id, "resourcePayload.blobBase64", rp.get_blob_base64())?.to_string())
        } else {
            None
        };
        let parent_resource_block_id = if rp.get_has_parent_resource_block_id() {
            Some(parse_block_id(&rp.get_parent_resource_block_id()?)?)
        } else {
            None
        };
        builder = builder.resource_payload(ResourcePayload {
            instance,
            uri,
            mime_type,
            size,
            text,
            blob_base64,
            parent_resource_block_id,
        });
    }

    // The builder's payload and error-flag setters imply a kind, role and
    // status for a block being authored. This one already has them.
    let mut block = builder.build();
    block.kind = kind;
    block.role = role;
    block.status = status;
    Ok(block)
}

/// [`StyleColor`] → the wire's `(kind, value)` pair:
/// 0 = none, 1 = indexed (value is the palette slot), 2 = rgb (value is
/// `0x00RRGGBB`).
fn style_color_to_wire(color: Option<StyleColor>) -> (u8, u32) {
    match color {
        None => (0, 0),
        Some(StyleColor::Indexed(n)) => (1, u32::from(n)),
        Some(StyleColor::Rgb(r, g, b)) => (
            2,
            (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
        ),
    }
}

/// Write styled spans into an already-sized `List(StyleSpan)` builder —
/// shared by the snapshot encoder and the change feed's `spansChanged` arm.
pub fn set_style_spans(
    mut list: capnp::struct_list::Builder<'_, wire::style_span::Owned>,
    spans: &[StyleSpan],
) {
    for (i, span) in spans.iter().enumerate() {
        let mut b = list.reborrow().get(i as u32);
        b.set_start(span.start);
        b.set_end(span.end);
        let (fg_kind, fg_value) = style_color_to_wire(span.fg);
        b.set_fg_kind(fg_kind);
        b.set_fg_value(fg_value);
        let (bg_kind, bg_value) = style_color_to_wire(span.bg);
        b.set_bg_kind(bg_kind);
        b.set_bg_value(bg_value);
        b.set_attrs(span.attrs.0);
    }
}

/// Write a block snapshot into its builder.
pub fn set_block_snapshot(
    builder: &mut wire::block_snapshot::Builder,
    block: &BlockSnapshot,
) {
    // Set ID
    {
        let mut id = builder.reborrow().init_id();
        set_block_id(&mut id, &block.id);
    }

    // Set parent_id if present
    if let Some(ref parent) = block.parent_id {
        builder.set_has_parent_id(true);
        let mut pid = builder.reborrow().init_parent_id();
        set_block_id(&mut pid, parent);
    } else {
        builder.set_has_parent_id(false);
    }

    builder.set_role(block.role.into());

    builder.set_status(block.status.into());
    builder.set_kind(block.kind.into());

    // Set basic fields (no author — derived from id.principal_id)
    builder.set_content(&block.content);
    builder.set_collapsed(block.collapsed);
    builder.set_created_at(block.created_at);

    // Set tool-specific fields
    if let Some(ref name) = block.tool_name {
        builder.set_tool_name(name);
    }
    if let Some(ref input) = block.tool_input {
        builder.set_tool_input(input);
    }
    if let Some(ref tc_id) = block.tool_call_id {
        let mut tcid = builder.reborrow().init_tool_call_id();
        set_block_id(&mut tcid, tc_id);
    }
    if let Some(code) = block.exit_code {
        builder.set_has_exit_code(true);
        builder.set_exit_code(code);
    }
    builder.set_is_error(block.is_error);
    if let Some(ref stderr) = block.stderr {
        builder.set_has_stderr(true);
        builder.set_stderr(stderr);
    }
    if let Some(ref signature) = block.signature {
        builder.set_has_signature(true);
        builder.set_signature(signature);
    }

    // Set output data if present
    if let Some(ref output) = block.output {
        set_output_data(builder.reborrow().init_output_data(), output);
    }

    // Set tool mechanism metadata
    if let Some(tk) = block.tool_kind {
        builder.set_has_tool_kind(true);
        builder.set_tool_kind(tk.into());
    }

    // Set file metadata
    if let Some(ref path) = block.file_path {
        builder.set_file_path(path);
    }

    // Set tool_use_id (LLM-assigned tool invocation ID)
    if let Some(ref tui) = block.tool_use_id {
        builder.set_tool_use_id(tui);
    }

    // Set content_type hint (MIME type)
    if block.content_type != ContentType::Plain {
        builder.set_content_type(block.content_type.as_mime());
    }

    // Set task lifecycle status (meaningful only on BlockKind::Task; "" on
    // the wire falls back to Open, same convention as content_type/Plain)
    if block.task_status != TaskStatus::default() {
        builder.set_task_status(block.task_status.as_str());
    }

    // Set kernel-derived summary (Thinking blocks only; "" on the wire falls
    // back to none, same convention as content_type/task_status).
    if let Some(ref summary) = block.summary {
        builder.set_summary(summary);
    }

    if let Some(ref edge_block) = block.edge_block {
        builder.set_has_edge_block_id(true);
        let mut eid = builder.reborrow().init_edge_block_id();
        set_block_id(&mut eid, edge_block);
    }
    if let Some(shown) = block.edge_shown {
        builder.set_has_edge_shown(true);
        builder.set_edge_shown(shown);
    }
    if let Some(ref input_source) = block.input_source {
        builder.set_input_source(input_source);
    }

    if !block.style_spans.is_empty() {
        set_style_spans(
            builder
                .reborrow()
                .init_style_spans(block.style_spans.len() as u32),
            &block.style_spans,
        );
    }
    if let Some(ref tag) = block.provenance {
        builder.set_provenance_transform(&tag.transform);
        builder.set_provenance_version(tag.version);
    }

    builder.set_ephemeral(block.ephemeral);
    builder.set_excluded(block.excluded);

    if let Some(tick) = block.tick {
        builder.set_has_tick(true);
        builder.set_tick(tick.get());
    }

    // Lane identity on materialized timeline cells (distinct from author in id.principalId).
    if let Some(ref track) = block.track {
        builder.set_has_track(true);
        builder.set_track(track.as_str());
    }

    // Set drift-specific fields if present
    if let Some(ref ctx) = block.source_context {
        builder.set_source_context(ctx.as_bytes());
    }
    if let Some(ref model) = block.source_model {
        builder.set_source_model(model);
    }
    if let Some(dk) = block.drift_kind {
        builder.set_has_drift_kind(true);
        builder.set_drift_kind(dk.into());
    }

    // Set error payload if present
    if let Some(ref payload) = block.error {
        builder.set_has_error_payload(true);
        let mut ep = builder.reborrow().init_error_payload();
        ep.set_category(payload.category.into());
        ep.set_severity(payload.severity.into());
        if let Some(ref code) = payload.code {
            ep.set_code(code);
        }
        if let Some(ref detail) = payload.detail {
            ep.set_detail(detail);
        }
        if let Some(ref span) = payload.span {
            ep.set_has_span(true);
            ep.set_span_line(span.line);
            ep.set_span_column(span.column);
            ep.set_span_length(span.length);
        }
        if let Some(sk) = payload.source_kind {
            ep.set_has_source_kind(true);
            ep.set_source_kind(sk.into());
        }
    }

    // Set notification payload if present
    if let Some(ref payload) = block.notification {
        builder.set_has_notification_payload(true);
        let mut np = builder.reborrow().init_notification_payload();
        np.set_instance(&payload.instance);
        np.set_kind(payload.kind.into());
        if let Some(level) = payload.level {
            np.set_has_level(true);
            np.set_level(level.into());
        }
        if !payload.tools.is_empty() {
            let mut tools_builder = np
                .reborrow()
                .init_tools(payload.tools.len() as u32);
            for (i, name) in payload.tools.iter().enumerate() {
                tools_builder.set(i as u32, name);
            }
        }
        if let Some(count) = payload.count {
            np.set_has_count(true);
            np.set_count(count as u32);
        }
        if let Some(ref detail) = payload.detail {
            np.set_detail(detail);
        }
    }

    if let Some(ref payload) = block.resource {
        builder.set_has_resource_payload(true);
        let mut rp = builder.reborrow().init_resource_payload();
        rp.set_instance(&payload.instance);
        rp.set_uri(&payload.uri);
        if let Some(ref mime) = payload.mime_type {
            rp.set_has_mime_type(true);
            rp.set_mime_type(mime);
        }
        if let Some(size) = payload.size {
            rp.set_has_size(true);
            rp.set_size(size);
        }
        if let Some(ref text) = payload.text {
            rp.set_has_text(true);
            rp.set_text(text);
        }
        if let Some(ref blob) = payload.blob_base64 {
            rp.set_has_blob(true);
            rp.set_blob_base64(blob);
        }
        if let Some(ref parent) = payload.parent_resource_block_id {
            rp.set_has_parent_resource_block_id(true);
            let mut pid = rp.reborrow().init_parent_resource_block_id();
            set_block_id(&mut pid, parent);
        }
    }
}

/// Fill a `BlockMetadata` builder from the typed metadata.
pub fn set_block_metadata(
    mut builder: wire::block_metadata::Builder<'_>,
    meta: &BlockMetadata,
) {
    if let Some(code) = meta.exit_code {
        builder.set_has_exit_code(true);
        builder.set_exit_code(code);
    }
    builder.set_is_error(meta.is_error);
    builder.set_content_type(meta.content_type.as_mime());
    builder.set_ephemeral(meta.ephemeral);
    if let Some(ref tui) = meta.tool_use_id {
        builder.set_tool_use_id(tui);
    }
    if let Some(ref stderr) = meta.stderr {
        builder.set_has_stderr(true);
        builder.set_stderr(stderr);
    }
    builder.set_task_status(meta.task_status.as_str());
    builder.set_summary(meta.summary.as_deref().unwrap_or(""));
}

/// Parse a Cap'n Proto `BlockMetadata` into the typed struct.
///
/// Lenient: malformed text fields degrade to defaults rather than erroring —
/// a metadata event is advisory, not load-bearing for protocol correctness.
pub fn parse_block_metadata(
    reader: wire::block_metadata::Reader<'_>,
) -> BlockMetadata {
    let content_type = reader
        .get_content_type()
        .ok()
        .and_then(|t| t.to_str().ok())
        .map(ContentType::from_mime)
        .unwrap_or_default();
    let tool_use_id = reader
        .get_tool_use_id()
        .ok()
        .and_then(|t| t.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned());
    let stderr = if reader.get_has_stderr() {
        reader
            .get_stderr()
            .ok()
            .and_then(|t| t.to_str().ok())
            .map(|s| s.to_owned())
    } else {
        None
    };
    let task_status = reader
        .get_task_status()
        .ok()
        .and_then(|t| t.to_str().ok())
        .and_then(TaskStatus::from_str)
        .unwrap_or_default();
    let summary = reader
        .get_summary()
        .ok()
        .and_then(|t| t.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned());
    BlockMetadata {
        exit_code: reader.get_has_exit_code().then(|| reader.get_exit_code()),
        is_error: reader.get_is_error(),
        content_type,
        ephemeral: reader.get_ephemeral(),
        tool_use_id,
        stderr,
        task_status,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use capnp::message::Builder as MessageBuilder;

    use super::*;

    /// Structured output containing only rich JSON remains present on snapshot
    /// reads, even when it has no node tree or headers.
    #[test]
    fn parse_block_snapshot_attaches_rich_json_only_output() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<wire::block_snapshot::Builder>();

        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        {
            let mut id_builder = builder.reborrow().init_id();
            id_builder.set_context_id(id.context_id.as_bytes());
            id_builder.set_principal_id(id.principal_id.as_bytes());
            id_builder.set_seq(id.seq);
        }
        builder.set_kind(wire::BlockKind::ToolResult);
        builder.set_role(wire::Role::Tool);
        builder.set_status(wire::Status::Done);
        builder.set_content("bass\nbassline");

        let rich = serde_json::json!(["bass", "bassline"]);
        {
            let mut od = builder.reborrow().init_output_data();
            od.set_rich_json(serde_json::to_string(&rich).unwrap().as_str());
            od.reborrow().init_root(0);
        }

        let reader = message
            .get_root_as_reader::<wire::block_snapshot::Reader>()
            .unwrap();
        let parsed = parse_block_snapshot(&reader).expect("parse_block_snapshot");

        let output = parsed.output.expect(
            "a rich_json-only OutputData must still attach — it is exactly a kj block's shape",
        );
        assert_eq!(output.rich_json, Some(rich), "rich_json must survive the round trip");
        assert!(output.root.is_empty(), "test premise: no node tree on the wire");
    }

    /// A snapshot message with the required fields, then whatever `fill` adds.
    fn snapshot_message(
        fill: impl FnOnce(&mut wire::block_snapshot::Builder<'_>),
    ) -> MessageBuilder<capnp::message::HeapAllocator> {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<wire::block_snapshot::Builder>();
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        set_block_id(&mut builder.reborrow().init_id(), &id);
        builder.set_kind(wire::BlockKind::Error);
        builder.set_content("body");
        fill(&mut builder);
        message
    }

    fn parse_message(
        message: &MessageBuilder<capnp::message::HeapAllocator>,
    ) -> Result<BlockSnapshot, DecodeError> {
        let reader = message
            .get_root_as_reader::<wire::block_snapshot::Reader>()
            .unwrap();
        parse_block_snapshot(&reader)
    }

    #[test]
    fn a_corrupt_text_field_is_an_error_and_not_an_absent_field() {
        const BAD: capnp::text::Reader<'static> = capnp::text::Reader(&[0xff, 0xfe]);
        type Fill = fn(&mut wire::block_snapshot::Builder<'_>);
        let cases: [(&str, Fill); 6] = [
            ("stderr", |b| {
                b.set_has_stderr(true);
                b.set_stderr(BAD);
            }),
            ("signature", |b| {
                b.set_has_signature(true);
                b.set_signature(BAD);
            }),
            ("sourceModel", |b| b.set_source_model(BAD)),
            ("sourceContext", |b| b.set_source_context(&[1, 2, 3])),
            ("errorPayload.detail", |b| {
                b.set_has_error_payload(true);
                b.reborrow().init_error_payload().set_detail(BAD);
            }),
            ("resourcePayload.uri", |b| {
                b.set_has_resource_payload(true);
                b.reborrow().init_resource_payload().set_uri(BAD);
            }),
        ];
        for (field, fill) in cases {
            let parsed = parse_message(&snapshot_message(fill));
            let error = parsed.expect_err(&format!("corrupt {field} parsed as absent"));
            assert!(error.to_string().contains(field), "{field}: {error}");
        }
    }

    /// The same message with the one value that differs between `a` and `b`
    /// replaced by an enumerant no schema defines.
    fn unknown_enumerant(
        build: impl Fn(u8) -> MessageBuilder<capnp::message::HeapAllocator>,
    ) -> Vec<u8> {
        let mut first = Vec::new();
        capnp::serialize::write_message(&mut first, &build(0)).unwrap();
        let mut second = Vec::new();
        capnp::serialize::write_message(&mut second, &build(1)).unwrap();
        // Block ids are random, so compare from the end, where the payload sits.
        let at = (0..first.len())
            .rev()
            .find(|&i| first[i] != second[i])
            .expect("the two messages differ");
        first[at] = 200;
        first
    }

    /// A newer kernel's category must cost the payload, not the block or the
    /// feed that carried it.
    #[test]
    fn an_unknown_payload_enumerant_keeps_the_block() {
        use wire::ErrorCategory as Wire;
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        let bytes = unknown_enumerant(|which| {
            let mut message = MessageBuilder::new_default();
            let mut b = message.init_root::<wire::block_snapshot::Builder>();
            set_block_id(&mut b.reborrow().init_id(), &id);
            b.set_kind(wire::BlockKind::Error);
            b.set_content("body");
            b.set_has_error_payload(true);
            b.init_error_payload()
                .set_category(if which == 0 { Wire::Tool } else { Wire::Stream });
            message
        });
        let message = capnp::serialize::read_message(&mut bytes.as_slice(), Default::default()).unwrap();
        let reader = message
            .get_root::<wire::block_snapshot::Reader>()
            .unwrap();
        let parsed = parse_block_snapshot(&reader).expect("the block survives");
        assert_eq!(parsed.content, "body");
        assert!(parsed.error.is_none(), "no category to report: {:?}", parsed.error);
    }

    /// A payload or the error flag implies a kind, role or status only while a
    /// block is being authored. A block that was sent keeps what was sent.
    #[test]
    fn a_payload_does_not_override_the_sent_kind_role_and_status() {
        let mut message = MessageBuilder::new_default();
        let mut b = message.init_root::<wire::block_snapshot::Builder>();
        set_block_id(
            &mut b.reborrow().init_id(),
            &BlockId::new(ContextId::new(), PrincipalId::new(), 1),
        );
        b.set_kind(wire::BlockKind::ToolResult);
        b.set_role(wire::Role::Tool);
        b.set_status(wire::Status::Waiting);
        b.set_is_error(true);
        b.set_has_error_payload(true);
        b.reborrow().init_error_payload();
        b.set_has_notification_payload(true);
        b.reborrow().init_notification_payload();
        b.set_has_resource_payload(true);
        b.init_resource_payload();
        let parsed = parse_message(&message).unwrap();
        assert_eq!(
            (parsed.kind, parsed.role, parsed.status),
            (BlockKind::ToolResult, Role::Tool, Status::Waiting)
        );
    }

    #[test]
    fn output_presence_survives_snapshot_decoding() {
        for present in [false, true] {
            let mut message = MessageBuilder::new_default();
            let mut builder = message.init_root::<wire::block_snapshot::Builder>();
            let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
            set_block_id(&mut builder.reborrow().init_id(), &id);
            builder.set_kind(wire::BlockKind::ToolResult);
            builder.set_content("plain stdout");
            if present { builder.init_output_data(); }
            let reader = message.get_root_as_reader::<wire::block_snapshot::Reader>().unwrap();
            let parsed = parse_block_snapshot(&reader).unwrap();
            assert_eq!(parsed.output.is_some(), present, "snapshot must preserve output pointer presence");
            assert_eq!(parsed.content, "plain stdout");
        }
    }
}
