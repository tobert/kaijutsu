//! Structured output (`OutputData`) on the wire.

use kaijutsu_types::{OutputData, OutputEntryType, OutputNode};

use crate::kaijutsu_capnp as wire;

// The domain type is `non_exhaustive`, so this direction needs a fallback arm.
fn entry_type_to_wire(et: OutputEntryType) -> wire::EntryType {
    use wire::EntryType;
    match et {
        OutputEntryType::Text => EntryType::Text,
        OutputEntryType::File => EntryType::File,
        OutputEntryType::Directory => EntryType::Directory,
        OutputEntryType::Executable => EntryType::Executable,
        OutputEntryType::Symlink => EntryType::Symlink,
        _ => EntryType::Text,
    }
}

fn set_output_node(
    mut builder: wire::output_node::Builder<'_>,
    node: &OutputNode,
) {
    builder.set_name(&node.name);
    builder.set_entry_type(entry_type_to_wire(node.entry_type));
    if let Some(ref text) = node.text {
        builder.set_has_text(true);
        builder.set_text(text);
    }
    if !node.cells.is_empty() {
        let mut cells = builder.reborrow().init_cells(node.cells.len() as u32);
        for (i, cell) in node.cells.iter().enumerate() {
            cells.set(i as u32, cell);
        }
    }
    if !node.children.is_empty() {
        let mut children = builder.reborrow().init_children(node.children.len() as u32);
        for (i, child) in node.children.iter().enumerate() {
            set_output_node(children.reborrow().get(i as u32), child);
        }
    }
}

/// Write structured output into its builder.
pub fn set_output_data(
    mut builder: wire::output_data::Builder<'_>,
    data: &OutputData,
) {
    if let Some(ref headers) = data.headers {
        builder.set_has_headers(true);
        let mut hlist = builder.reborrow().init_headers(headers.len() as u32);
        for (i, h) in headers.iter().enumerate() {
            hlist.set(i as u32, h);
        }
    }
    if !data.root.is_empty() {
        let mut root = builder.reborrow().init_root(data.root.len() as u32);
        for (i, node) in data.root.iter().enumerate() {
            set_output_node(root.reborrow().get(i as u32), node);
        }
    }
    if let Some(ref rich) = data.rich_json {
        match serde_json::to_string(rich) {
            Ok(s) => builder.set_rich_json(s.as_str()),
            Err(e) => log::error!("set_output_data: rich_json serialize failed: {e}"),
        }
    }
}

fn entry_type_from_wire(et: wire::EntryType) -> OutputEntryType {
    use wire::EntryType;
    match et {
        EntryType::Text => OutputEntryType::Text,
        EntryType::File => OutputEntryType::File,
        EntryType::Directory => OutputEntryType::Directory,
        EntryType::Executable => OutputEntryType::Executable,
        EntryType::Symlink => OutputEntryType::Symlink,
    }
}

fn parse_output_node(
    reader: wire::output_node::Reader<'_>,
) -> Result<OutputNode, capnp::Error> {
    let name = reader.get_name()?.to_str()?.to_owned();
    let entry_type = entry_type_from_wire(reader.get_entry_type()?);
    let text = if reader.get_has_text() {
        Some(reader.get_text()?.to_str()?.to_owned())
    } else {
        None
    };
    let cells_reader = reader.get_cells()?;
    let mut cells = Vec::with_capacity(cells_reader.len() as usize);
    for i in 0..cells_reader.len() {
        cells.push(cells_reader.get(i)?.to_str()?.to_owned());
    }
    let children_reader = reader.get_children()?;
    let mut children = Vec::with_capacity(children_reader.len() as usize);
    for i in 0..children_reader.len() {
        children.push(parse_output_node(children_reader.get(i))?);
    }
    // `OutputNode` is `#[non_exhaustive]`; `text` stays conditional (`None` vs `Some("")` matters).
    let mut node = OutputNode::new(name)
        .with_entry_type(entry_type)
        .with_cells(cells)
        .with_children(children);
    if let Some(text) = text {
        node = node.with_text(text);
    }
    Ok(node)
}

/// Read structured output. A node's `line` is not on the wire.
pub fn parse_output_data(
    reader: wire::output_data::Reader<'_>,
) -> Result<OutputData, capnp::Error> {
    let headers = if reader.get_has_headers() {
        let hlist = reader.get_headers()?;
        let mut v = Vec::with_capacity(hlist.len() as usize);
        for i in 0..hlist.len() {
            v.push(hlist.get(i)?.to_str()?.to_owned());
        }
        Some(v)
    } else {
        None
    };
    let root_reader = reader.get_root()?;
    let mut root = Vec::with_capacity(root_reader.len() as usize);
    for i in 0..root_reader.len() {
        root.push(parse_output_node(root_reader.get(i))?);
    }
    // `OutputData` is `#[non_exhaustive]`.
    let mut data = OutputData::nodes(root);
    if let Some(headers) = headers {
        data = data.with_headers(headers);
    }
    // richJson: empty string = none. Malformed JSON logs loud without failing the snapshot.
    let rich_json_text = reader.get_rich_json()?.to_str()?;
    if !rich_json_text.is_empty() {
        match serde_json::from_str::<serde_json::Value>(rich_json_text) {
            Ok(v) => data = data.with_rich_json(v),
            Err(e) => {
                log::error!("parse_output_data: rich_json did not parse as JSON: {e}")
            }
        }
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use capnp::message::Builder as MessageBuilder;

    use super::*;

    #[test]
    fn parse_output_data_rich_json_round_trip() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<wire::output_data::Builder>();
        let rich = serde_json::json!(["a", "b"]);
        builder.set_rich_json(serde_json::to_string(&rich).unwrap().as_str());
        // root left empty — a rich_json-only payload (kj's shape).
        builder.reborrow().init_root(0);

        let reader = message
            .get_root_as_reader::<wire::output_data::Reader>()
            .unwrap();
        let data = parse_output_data(reader).expect("parse_output_data");

        assert_eq!(
            data.rich_json,
            Some(rich),
            "rich_json must survive the capnp round trip intact"
        );
        assert!(data.root.is_empty(), "root was never set on the wire");
    }

    #[test]
    fn parse_output_data_no_rich_json_stays_none() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<wire::output_data::Builder>();
        builder.reborrow().init_root(0);

        let reader = message
            .get_root_as_reader::<wire::output_data::Reader>()
            .unwrap();
        let data = parse_output_data(reader).expect("parse_output_data");

        assert_eq!(data.rich_json, None);
    }

    #[test]
    fn rich_json_present_lands_on_wire_as_json_text() {
        let data = kaijutsu_types::OutputData::new()
            .with_rich_json(serde_json::json!(["bass", "bassline"]));

        let mut message = MessageBuilder::new_default();
        set_output_data(
            message.init_root::<wire::output_data::Builder>(),
            &data,
        );
        let reader = message
            .get_root_as_reader::<wire::output_data::Reader>()
            .unwrap();

        let wire_text = reader.get_rich_json().unwrap().to_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(wire_text).unwrap();
        assert_eq!(parsed, serde_json::json!(["bass", "bassline"]));
    }

    #[test]
    fn rich_json_absent_leaves_wire_field_empty() {
        let data = kaijutsu_types::OutputData::new();

        let mut message = MessageBuilder::new_default();
        set_output_data(
            message.init_root::<wire::output_data::Builder>(),
            &data,
        );
        let reader = message
            .get_root_as_reader::<wire::output_data::Reader>()
            .unwrap();

        assert_eq!(
            reader.get_rich_json().unwrap().to_str().unwrap(),
            "",
            "no rich_json → wire field must stay empty"
        );
    }
}
