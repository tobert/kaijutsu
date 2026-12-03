//! The loaded set (`docs/tools.md`): the bound tools whose definitions a
//! context's requests carry, read from the `ToolLoaded` notification blocks
//! in its log. The binding stays the permission; this is only attention.

use std::collections::BTreeSet;

use kaijutsu_types::{BlockKind, BlockSnapshot, NotificationKind, NotificationPayload, Status};

use super::InstanceId;

/// `(instance, tool)`: the tool's own name on its instance, not the visible name.
pub type LoadedTool = (InstanceId, String);

/// Whether `block` records a load.
pub fn is_tool_load(block: &BlockSnapshot) -> bool {
    block.kind == BlockKind::Notification
        && block.notification.as_ref().is_some_and(|n| n.kind == NotificationKind::ToolLoaded)
}

/// Every tool loaded by a counted load in `blocks`. An excluded or draft
/// load does not count, so `kj stage exclude` and a fork drop it.
pub fn loaded_set(blocks: &[BlockSnapshot]) -> BTreeSet<LoadedTool> {
    blocks
        .iter()
        .filter(|b| is_tool_load(b) && !b.excluded && b.status != Status::Draft)
        .filter_map(|b| b.notification.as_ref())
        .flat_map(|n| {
            let instance = InstanceId::new(n.instance.as_str());
            n.tools.iter().map(move |t| (instance.clone(), t.clone()))
        })
        .collect()
}

/// The payload of one load: `tools` on `instance`.
pub fn load_payload(instance: &InstanceId, tools: Vec<String>) -> NotificationPayload {
    NotificationPayload {
        instance: instance.as_str().to_string(),
        kind: NotificationKind::ToolLoaded,
        level: None,
        count: Some(tools.len()),
        tools,
        detail: None,
    }
}

/// Load every tool `context` is bound to, for tests written before loading
/// existed that expect a request to offer the whole binding.
#[cfg(test)]
pub(crate) async fn load_every_bound_tool(kernel: &crate::Kernel, context: kaijutsu_types::ContextId) {
    let bound = kernel.list_bound_tools(context, kaijutsu_types::PrincipalId::system()).await.unwrap();
    let mut groups: Vec<(InstanceId, Vec<String>)> = Vec::new();
    for (_, kt) in bound {
        match groups.iter_mut().find(|(i, _)| *i == kt.instance) {
            Some((_, tools)) => tools.push(kt.name),
            None => groups.push((kt.instance, vec![kt.name])),
        }
    }
    for (instance, tools) in groups {
        kernel.blocks().insert_notification_block_as(context, None, &load_payload(&instance, tools), "load", None).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockId, ContextId, PrincipalId};

    fn block(payload: NotificationPayload) -> BlockSnapshot {
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        BlockSnapshot::notification_block(id, None, payload, "load")
    }

    #[test]
    fn the_loaded_set_counts_only_live_loads() {
        let file = InstanceId::new("builtin.file");
        let shell = InstanceId::new("builtin.shell");
        let read = block(load_payload(&file, vec!["read".into(), "edit".into()]));
        let mut excluded = block(load_payload(&shell, vec!["shell".into()]));
        excluded.excluded = true;
        let mut draft = block(load_payload(&shell, vec!["shell".into()]));
        draft.status = Status::Draft;
        let mut added = block(load_payload(&shell, vec!["shell".into()]));
        added.notification.as_mut().unwrap().kind = NotificationKind::ToolAdded;

        let set = loaded_set(&[read, excluded, draft, added]);
        let want: BTreeSet<LoadedTool> =
            [(file.clone(), "edit".to_string()), (file, "read".to_string())].into();
        assert_eq!(set, want);
    }
}
