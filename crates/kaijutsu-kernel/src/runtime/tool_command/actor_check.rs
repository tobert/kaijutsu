//! Only a passive, unchained check can outlive an actor's execution lease.
//! A receipt for the outer shell is not proof that an inner job has drained.

use super::*;

fn passive(source: &str) -> bool {
    let Ok(program) = kaish_kernel::parser::parse(source) else { return false };
    let [kaish_kernel::ast::Stmt::Command(command)] = program.statements.as_slice() else { return false };
    if !command.redirects.is_empty() { return false; }
    let Some(args) = crate::kj::yield_intent::standalone_kj(source) else { return false };
    matches!(args.first().map(String::as_str), Some("wait"))
        && args.iter().any(|s| matches!(s.as_str(), "--topic" | "--from"))
        && matches!(crate::kj::effect::classify(&args), Ok(crate::kj::effect::Effect::Read))
}

impl ToolCommand {
    pub(super) async fn track_check(&self, receipt: &ShellOperationReceipt) -> bool {
        if self.stdin.is_some() || !passive(&self.code) || self.call.inv.tool_call.is_none() { return false; }
        // A result hook may need to raise a context-local ask at settlement.
        let hooks = self.broker.hooks().read().await;
        if !hooks.post_call.entries.is_empty() || !hooks.on_error.entries.is_empty() { return false; }
        self.kernel.kernel_db().lock().track_actor_check(&self.call.inv, &receipt.operation_id).is_ok()
    }
}

#[cfg(test)]
#[test]
fn only_literal_passive_checks_can_detach() {
    let wait = "kj wait --topic 'abcd1234' --after 1 --timeout 25";
    assert!(passive(wait));
    for source in [format!("{wait} &"), format!("{wait} && echo ok"), format!("{wait} > /work/output"),
        "kj wait --topic $TOPIC".into(), "kj wait --job 1".into(), "echo ok".into()]
    {
        assert!(!passive(&source), "{source}");
    }
}
