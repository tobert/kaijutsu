//! Changing a context's reasoning effort inside its conversation.
//!
//! The Responses API takes a `configuration_update` item in the input. From
//! its place on, replies use its effort until another update; the request's
//! own `reasoning.effort` stays what it was, so the cached prefix holds. The
//! item must be replayed in its place, so each one is a block of its own
//! ([`change_payload`]) that is never moved or edited.
//!
//! `kj drive` only marks its prompt with the effort asked for
//! ([`ask_payload`]), which is not sent. The turn that opens on the prompt
//! compares that with the effort in force and appends a change when they
//! differ ([`change_for_turn`]), after its input, as Codex does.
//!
//! An ask can stand for a span: until it ends, every turn that asks for
//! nothing else runs at it. The log is the only place a span is kept, so it
//! survives a restart, a fork carries it, and a rotation that starts from a
//! handoff ends it.

use kaijutsu_types::{BlockId, BlockSnapshot, Role};
use serde_json::{Value, json};

use super::{BackendKind, ProviderRaw, RESPONSES_DIALECT};

/// The Responses input item type that changes settings mid-conversation.
pub const UPDATE_ITEM: &str = "configuration_update";

/// GPT-6.3 Astra's own pacing, as a slot or a turn names it. It fits a long
/// task: the model may think longer than at `max`, or hardly at all.
pub const PERSISTENT: &str = "persistent";

/// The efforts a turn or a span may ask for.
pub const TURN_EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", PERSISTENT];

/// The longest span a change may stand for.
pub const LONGEST_SPAN_MS: i64 = 24 * 60 * 60 * 1000;

/// The type of our own mark on a prompt.
const ASK: &str = "kaijutsu_effort";

/// `effort` as the Responses API spells it. Codex sends `disabled` for its
/// persistent mode.
pub fn wire(effort: &str) -> &str {
    if effort == PERSISTENT { "disabled" } else { effort }
}

/// The input item that sets `effort` from its place on.
pub fn update_item(effort: &str) -> Value {
    json!({ "type": UPDATE_ITEM, "reasoning": { "effort": wire(effort) } })
}

fn payload(block: Value) -> String {
    serde_json::to_string(&ProviderRaw { dialect: RESPONSES_DIALECT.into(), block }).expect("a provider record serializes")
}

/// `provider_payload` for a prompt whose turn asks for `effort`. With
/// `until`, in Unix milliseconds, later turns run at it too until then; a
/// time already past ends an earlier span.
pub(crate) fn ask_payload(effort: &str, until: Option<i64>) -> String {
    payload(json!({ "type": ASK, "effort": effort, "until": until }))
}

/// `provider_payload` for the block that changes the effort.
pub(crate) fn change_payload(effort: &str) -> String {
    payload(json!({ "type": UPDATE_ITEM, "reasoning": { "effort": effort } }))
}

/// Whether `model` paces itself at [`PERSISTENT`].
pub(crate) fn model_persists(model: &str) -> bool {
    model == "gpt-6.3-astra"
}

fn read(block: &BlockSnapshot, kind: &str) -> Option<Value> {
    if block.role == Role::Model {
        return None;
    }
    let raw: ProviderRaw = serde_json::from_str(block.provider_payload.as_deref()?).ok()?;
    (raw.dialect == RESPONSES_DIALECT && raw.block["type"] == kind).then_some(raw.block)
}

/// The effort from `block` on, if it is a change.
pub(crate) fn changed(block: &BlockSnapshot) -> Option<String> {
    Some(read(block, UPDATE_ITEM)?["reasoning"]["effort"].as_str()?.to_string())
}

/// The effort `block` asks for and when its span ends.
fn asked(block: &BlockSnapshot) -> Option<(String, Option<i64>)> {
    let ask = read(block, ASK)?;
    Some((ask["effort"].as_str()?.to_string(), ask["until"].as_i64()))
}

/// The `<major>.<minor>` in a `gpt-<major>[.<minor>]` model name. `None` for
/// a name that does not say, such as a gateway's own.
pub(crate) fn gpt_version(model: &str) -> Option<(u32, u32)> {
    let mut parts = model.strip_prefix("gpt-")?.split('-').next()?.split('.').map(str::parse::<u32>);
    match (parts.next()?, parts.next()) {
        (Ok(major), None) => Some((major, 0)),
        (Ok(major), Some(Ok(minor))) => Some((major, minor)),
        _ => None,
    }
}

/// Whether `model` takes a `configuration_update` item: `gpt-6-astra`, and
/// every GPT model from 6.1, as Codex's model list has them.
pub(crate) fn model_takes_updates(model: &str) -> bool {
    gpt_version(model).is_some_and(|version| version >= (6, 1)) || model == "gpt-6-astra"
}

/// Whether a context on `model` of a `kind` backend can change effort for
/// one turn.
pub(crate) fn supports_updates(kind: BackendKind, model: &str) -> bool {
    matches!(kind, BackendKind::ChatGpt | BackendKind::OpenAiResponses) && model_takes_updates(model)
}

/// The change the turn opened by `opening` must append, if any: from the
/// effort in force to its own ask, a running span's, or the slot's `base`.
/// `sent` tells whether hydration keeps the block at an index; a change
/// outside a hydration window is not in force.
pub(crate) fn change_for_turn(
    blocks: &[BlockSnapshot], sent: impl Fn(usize) -> bool, opening: &BlockId, base: &str, model: &str, now_ms: i64,
) -> Option<String> {
    let mut eligible = blocks.iter().enumerate().rev().filter(|(_, block)| super::hydrate::is_history_eligible(block));
    let in_force = eligible.clone().filter(|(at, _)| sent(*at)).find_map(|(_, block)| changed(block));
    let own = eligible.clone().find(|(_, block)| block.id == *opening).and_then(|(_, block)| asked(block));
    let right = match own {
        Some((effort, _)) => effort,
        None => eligible
            .find_map(|(_, block)| asked(block).and_then(|(effort, until)| Some((effort, until?))))
            .filter(|(_, until)| *until > now_ms)
            .map_or_else(|| base.to_string(), |(effort, _)| effort),
    };
    // A context can move to a model without the mode while a span stands.
    let right = if right == PERSISTENT && !model_persists(model) { base.to_string() } else { right };
    (in_force.as_deref().unwrap_or(base) != right).then_some(right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockKind, ContextId, PrincipalId};

    const MODEL: &str = "gpt-6.3-astra";

    fn block(seq: u64, role: Role, payload: Option<String>) -> BlockSnapshot {
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), seq);
        let mut block = BlockSnapshot::text(id, None, role, format!("b{seq}"));
        assert_eq!(block.kind, BlockKind::Text);
        block.provider_payload = payload;
        block
    }

    fn change(seq: u64, effort: &str) -> BlockSnapshot {
        let mut block = block(seq, Role::System, Some(change_payload(effort)));
        block.kind = BlockKind::Notification;
        block
    }

    fn ask(seq: u64, effort: &str, until: Option<i64>) -> BlockSnapshot {
        block(seq, Role::User, Some(ask_payload(effort, until)))
    }

    /// What the turn opened by the block at `opening` appends.
    fn turn(log: &[BlockSnapshot], opening: usize, now_ms: i64) -> Option<String> {
        change_for_turn(log, |_| true, &log[opening].id, "medium", MODEL, now_ms)
    }

    #[test]
    fn a_change_lasts_one_turn() {
        let mut log = vec![block(1, Role::User, None)];
        assert_eq!(turn(&log, 0, 0), None);
        log.push(ask(2, "max", None));
        assert_eq!(turn(&log, 1, 0).as_deref(), Some("max"));
        log.push(change(3, "max"));
        assert_eq!(turn(&log, 1, 0), None, "the change is made once");
        log.push(block(4, Role::Model, None));
        assert_eq!(turn(&log, 3, 0).as_deref(), Some("medium"), "also for a turn that opens on a reply");
        log.push(change(5, "medium"));
        log.push(block(6, Role::User, None));
        assert_eq!(turn(&log, 5, 0), None);
    }

    /// Each of two queued prompts gets its own effort, though the first
    /// turn's log already holds the second prompt.
    #[test]
    fn queued_turns_keep_their_own_efforts() {
        let mut log = vec![ask(1, "max", None), ask(2, "low", None)];
        assert_eq!(turn(&log, 0, 0).as_deref(), Some("max"));
        log.push(change(3, "max"));
        assert_eq!(turn(&log, 1, 0).as_deref(), Some("low"));
    }

    /// A span holds over later turns, also after a turn at another effort,
    /// until it ends or is ended early.
    #[test]
    fn a_span_holds_until_it_ends() {
        let mut log = vec![ask(1, PERSISTENT, Some(1_000)), change(2, PERSISTENT), block(3, Role::User, None)];
        assert_eq!(turn(&log, 2, 999), None, "the span stands");
        assert_eq!(turn(&log, 2, 1_000).as_deref(), Some("medium"), "the span ended");
        log.extend([ask(4, "max", None), change(5, "max"), block(6, Role::User, None)]);
        assert_eq!(turn(&log, 5, 999).as_deref(), Some(PERSISTENT));
        log.extend([ask(7, "medium", Some(0)), change(8, "medium"), block(9, Role::User, None)]);
        assert_eq!(turn(&log, 8, 999), None, "an ended span stays ended");
    }

    /// A change that hydration leaves out is not in force, so a span makes
    /// it again.
    #[test]
    fn a_change_outside_the_window_is_made_again() {
        let log = [ask(1, "max", Some(1_000)), change(2, "max"), block(3, Role::User, None)];
        let windowed = change_for_turn(&log, |at| at == 2, &log[2].id, "medium", MODEL, 0);
        assert_eq!(windowed.as_deref(), Some("max"));
        let mut excluded = log.clone();
        excluded[1].excluded = true;
        assert_eq!(turn(&excluded, 2, 0).as_deref(), Some("max"));
    }

    #[test]
    fn a_model_without_the_mode_keeps_its_own_effort_in_a_persistent_span() {
        let log = [ask(1, PERSISTENT, Some(1_000)), block(2, Role::User, None)];
        assert_eq!(change_for_turn(&log, |_| true, &log[1].id, "medium", "gpt-6.1-sol", 0), None);
    }

    /// `persistent` goes out as `disabled`.
    #[test]
    fn the_wire_item_has_the_wire_effort() {
        assert_eq!(update_item(PERSISTENT), json!({ "type": "configuration_update", "reasoning": { "effort": "disabled" } }));
        assert_eq!(update_item("max")["reasoning"]["effort"], "max");
    }

    #[test]
    fn only_models_that_take_updates_support_them() {
        for (model, takes) in [("gpt-6.3-astra", true), ("gpt-6-astra", true), ("gpt-6.1-terra", true), ("gpt-6-luna", false), ("gpt-5.6-sol", false), ("local", false)] {
            assert_eq!(supports_updates(BackendKind::ChatGpt, model), takes, "{model}");
        }
        assert!(!supports_updates(BackendKind::OpenAiChat, "gpt-6.3-astra"));
    }
}
