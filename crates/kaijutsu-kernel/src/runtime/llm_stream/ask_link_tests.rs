use super::*;

fn pending_refusal(ask: &str) -> McpError {
    McpError::refused_gate(
        kaijutsu_types::RefusalKind::Pending,
        "shell_write",
        Some(kaijutsu_types::AskRef {
            request_id: ask.to_string(),
            status: kaijutsu_types::AskStatus::Pending,
        }),
        "nothing was run",
    )
}

/// The settle sites have nothing to hand the ledger if the mapping drops
/// the ask id — the link would silently never write.
#[test]
fn a_pending_refusal_carries_its_ask_id_out_of_the_mapping() {
    let out = map_tool_dispatch_result("shell_write", Err(pending_refusal("01a05d19-ask")));
    assert_eq!(out.status, Status::Waiting, "a pending ask is not a failure");
    assert_eq!(
        out.ask_id.as_deref(),
        Some("01a05d19-ask"),
        "the ask id must reach the settle site that links the pair"
    );
}

/// A denial settles its blocks `Error`: there is nothing left holding the
/// ask, so there is nothing to link.
#[test]
fn a_denial_carries_no_ask_to_link() {
    let denied = McpError::refused_gate(
        kaijutsu_types::RefusalKind::Denied,
        "shell_write",
        None,
        "not this time",
    );
    let out = map_tool_dispatch_result("shell_write", Err(denied));
    assert_eq!(out.status, Status::Error);
    assert_eq!(out.ask_id, None);
}


