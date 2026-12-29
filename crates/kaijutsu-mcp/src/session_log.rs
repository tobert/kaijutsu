//! Reading an external agent's session log as the blocks to mirror.
//!
//! A host that keeps a log of its session is mirrored from that log. Its hooks
//! say only that there may be more to read. [`SessionLog`] is the
//! host-neutral shape; [`AgyLog`] reads Antigravity's `transcript_full.jsonl`.
//! The format is the host's and undocumented, so a row this module does not
//! recognize is skipped rather than guessed at.

use std::collections::VecDeque;

use kaijutsu_types::{Role, SourcePos};
use serde_json::Value;

/// One block of a session log, at its position in that log.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub pos: SourcePos,
    pub body: Body,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    Text { role: Role, content: String },
    Thinking(String),
    ToolCall { name: String, input: Value },
    /// `call` is the whole call entry: it may be older than the cursor, and the
    /// writer needs its position to name the block it answers.
    ToolResult { call: Box<Entry>, content: String, is_error: bool },
}

/// What one read of a log found.
#[derive(Debug, Default)]
pub struct Read {
    /// The blocks after the cursor, oldest first.
    pub entries: Vec<Entry>,
    /// Rows that could not be read, for the operator.
    pub warnings: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LogError {
    /// The log ends before the last mirrored step: it was rewritten, and no
    /// position in it can be trusted to mean what it did.
    Backwards { cursor: u64, last: u64 },
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Backwards { cursor, last } => write!(
                f,
                "the session log ends at step {last}, before the mirrored step {cursor}; nothing was mirrored"
            ),
        }
    }
}

pub trait SessionLog {
    /// The entries of `log` after `cursor`; all of them with no cursor.
    fn entries_after(&self, log: &str, cursor: Option<SourcePos>) -> Result<Read, LogError>;
}

/// Antigravity's `transcript_full.jsonl`: one row per step.
#[derive(Debug, Clone, Copy, Default)]
pub struct AgyLog;

impl SessionLog for AgyLog {
    fn entries_after(&self, log: &str, cursor: Option<SourcePos>) -> Result<Read, LogError> {
        let mut found = Read::default();
        // Calls of the last planner row that no result has answered yet. The
        // log gives no call ids, so results answer them in order.
        let mut unanswered: VecDeque<Entry> = VecDeque::new();
        let mut last = None;
        let mut lines = log.split_inclusive('\n').enumerate().peekable();
        while let Some((number, line)) = lines.next() {
            if line.trim().is_empty() {
                continue;
            }
            let row = serde_json::from_str::<Value>(line).ok();
            let Some((step, row)) = row.as_ref().and_then(|row| Some((row.get("step_index")?.as_u64()?, row))) else {
                // An unfinished last line is still being written.
                if lines.peek().is_some() || line.ends_with('\n') {
                    found.warnings.push(format!("session log line {} is not a row; skipped", number + 1));
                    unanswered.clear();
                }
                continue;
            };
            // A row behind one already read may have been appended after the
            // cursor passed it. The kernel keeps one block per position, so
            // offering it again is safe.
            let late = last.is_some_and(|last| step < last);
            last = Some(last.map_or(step, |last: u64| last.max(step)));
            for entry in entries_of(step, row, &mut unanswered) {
                if late || cursor.is_none_or(|cursor| entry.pos > cursor) {
                    found.entries.push(entry);
                }
            }
        }
        if let Some(cursor) = cursor {
            let last = last.unwrap_or(0);
            if last < cursor.step {
                return Err(LogError::Backwards { cursor: cursor.step, last });
            }
        }
        Ok(found)
    }
}

/// The blocks one row stands for. A planner row's parts are fixed by kind
/// (thinking 0, text 1, calls from 2) so a position never depends on which of
/// them the row has.
fn entries_of(step: u64, row: &Value, unanswered: &mut VecDeque<Entry>) -> Vec<Entry> {
    let field = |name: &str| row.get(name).and_then(Value::as_str).filter(|v| !v.trim().is_empty());
    let kind = field("type").unwrap_or_default();
    let content = field("content");
    let entry = |part, body| Entry { pos: SourcePos { step, part }, body };
    let text = |role, content: String| entry(0, Body::Text { role, content });

    match kind {
        "USER_INPUT" => {
            unanswered.clear();
            content.map(|c| text(Role::User, user_request(c).to_string())).into_iter().collect()
        }
        "PLANNER_RESPONSE" => {
            unanswered.clear();
            let mut entries = Vec::new();
            if let Some(thinking) = field("thinking") {
                entries.push(entry(0, Body::Thinking(thinking.to_string())));
            }
            if let Some(content) = content {
                entries.push(entry(1, Body::Text { role: Role::Model, content: content.to_string() }));
            }
            let calls = row.get("tool_calls").and_then(Value::as_array).into_iter().flatten();
            for (part, call) in (2..).zip(calls) {
                let call = entry(part, Body::ToolCall {
                    name: call.get("name").and_then(Value::as_str).unwrap_or("unknown").to_string(),
                    input: call.get("args").cloned().unwrap_or(Value::Null),
                });
                unanswered.push_back(call.clone());
                entries.push(call);
            }
            entries
        }
        "SYSTEM_MESSAGE" => content
            .and_then(system_notice)
            .map(|c| text(Role::System, c.to_string()))
            .into_iter()
            .collect(),
        "CHECKPOINT" => vec![text(Role::System, match content {
            Some(content) => format!("Context checkpoint:\n{content}"),
            None => "Context checkpoint".to_string(),
        })],
        // A call the host could not parse gets this in place of a result.
        "ERROR_MESSAGE" => {
            let Some(content) = content.or_else(|| field("error")).map(str::to_string) else { return Vec::new() };
            match unanswered.pop_front() {
                Some(call) => vec![entry(0, Body::ToolResult { call: Box::new(call), content, is_error: true })],
                None => vec![text(Role::System, content)],
            }
        }
        // Every other row the model produced is the answer to a call.
        _ if field("source") == Some("MODEL") => {
            let content = content.or_else(|| field("error")).unwrap_or_default().to_string();
            match answered_by(kind, unanswered) {
                Some(call) => {
                    let is_error = field("status") == Some("ERROR");
                    vec![entry(0, Body::ToolResult { call: Box::new(call), content, is_error })]
                }
                None => vec![text(Role::System, format!("Tool result with no matching call ({kind}):\n{content}"))],
            }
        }
        _ => Vec::new(),
    }
}

/// The waiting call a result row of type `kind` answers. A typed row names its
/// tool, and calls ahead of that one got no result; any other row answers the
/// oldest.
fn answered_by(kind: &str, unanswered: &mut VecDeque<Entry>) -> Option<Entry> {
    let tools: &[&str] = match kind {
        "VIEW_FILE" => &["view_file"],
        "GREP_SEARCH" => &["grep_search"],
        "LIST_DIRECTORY" => &["list_dir"],
        "CODE_ACTION" => &["replace_file_content", "write_to_file"],
        "RUN_COMMAND" => &["run_command"],
        _ => return unanswered.pop_front(),
    };
    let at = unanswered.iter().position(
        |call| matches!(&call.body, Body::ToolCall { name, .. } if tools.contains(&name.as_str())),
    )?;
    unanswered.drain(..=at).next_back()
}

/// What the person typed, without the wrapper the host puts around it.
fn user_request(content: &str) -> &str {
    between(content, "<USER_REQUEST>", "</USER_REQUEST>").unwrap_or(content)
}

/// A system message's body, or `None` for one that carries our own hook's
/// words back: drift and mirror errors are not news to the context.
fn system_notice(content: &str) -> Option<&str> {
    let body = between(content, "<SYSTEM_MESSAGE>", "</SYSTEM_MESSAGE>").unwrap_or(content);
    let ours = body.contains("injected by a")
        && ["[Drift from ", "[kaijutsu-mcp", "kaijutsu: hook "].iter().any(|mark| body.contains(mark));
    (!ours).then_some(body)
}

/// The text inside the last `open`…`close` pair. The host's preamble names the
/// tag before using it, so the pair is found from the end.
fn between<'a>(content: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let end = content.rfind(close)?;
    let start = content[..end].rfind(open)? + open.len();
    Some(content[start..end].trim_matches('\n'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn log(rows: &[Value]) -> String {
        rows.iter().map(|row| format!("{row}\n")).collect()
    }

    fn row(step: u64, source: &str, kind: &str, content: &str) -> Value {
        json!({"step_index": step, "source": source, "type": kind, "status": "DONE", "content": content})
    }

    fn user(step: u64, text: &str) -> Value {
        let wrapped = format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>");
        row(step, "USER_EXPLICIT", "USER_INPUT", &wrapped)
    }

    fn read(text: &str, cursor: Option<SourcePos>) -> Vec<Entry> {
        AgyLog.entries_after(text, cursor).unwrap().entries
    }

    fn at(step: u64, part: u32) -> SourcePos {
        SourcePos { step, part }
    }

    fn text(entry: &Entry) -> (Role, &str) {
        match &entry.body {
            Body::Text { role, content } => (*role, content),
            other => panic!("not a text entry: {other:?}"),
        }
    }

    fn turn_with_tools() -> String {
        log(&[
            user(0, "look around"),
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "thinking": "where to start", "content": "Reading two files.",
                "tool_calls": [{"name": "read_file", "args": {"Path": "a"}}, {"name": "run_command", "args": {"CommandLine": "ls"}}]}),
            row(2, "MODEL", "VIEW_FILE", "contents of a"),
            json!({"step_index": 3, "source": "MODEL", "type": "RUN_COMMAND", "status": "ERROR", "content": "ls failed"}),
            row(4, "MODEL", "PLANNER_RESPONSE", "Done."),
        ])
    }

    #[test]
    fn a_prompt_is_read_without_its_wrapper() {
        let entries = read(&log(&[user(0, "hello\nthere")]), None);
        assert_eq!(entries.len(), 1);
        assert_eq!(text(&entries[0]), (Role::User, "hello\nthere"));
    }

    #[test]
    fn a_turn_becomes_thinking_text_calls_and_results_in_order() {
        let entries = read(&turn_with_tools(), None);
        let positions: Vec<_> = entries.iter().map(|e| e.pos).collect();
        assert_eq!(positions, [at(0, 0), at(1, 0), at(1, 1), at(1, 2), at(1, 3), at(2, 0), at(3, 0), at(4, 1)]);
        assert_eq!(entries[1].body, Body::Thinking("where to start".into()));
        assert_eq!(text(&entries[2]), (Role::Model, "Reading two files."));
        assert_eq!(entries[3].body, Body::ToolCall { name: "read_file".into(), input: json!({"Path": "a"}) });
        let Body::ToolResult { call, content, is_error } = &entries[6].body else { panic!("not a result") };
        assert_eq!((call.pos, content.as_str(), *is_error), (at(1, 3), "ls failed", true));
    }

    #[test]
    fn a_result_after_the_cursor_still_names_its_call() {
        let entries = read(&turn_with_tools(), Some(at(2, 0)));
        assert_eq!(entries.iter().map(|e| e.pos).collect::<Vec<_>>(), [at(3, 0), at(4, 1)]);
        let Body::ToolResult { call, .. } = &entries[0].body else { panic!("not a result") };
        assert_eq!(call.pos, at(1, 3));
    }

    #[test]
    fn a_wake_up_adds_a_notice_and_no_prompt() {
        let notice = "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\ntask done\n</SYSTEM_MESSAGE>";
        let text_log = log(&[user(0, "go"), row(1, "MODEL", "PLANNER_RESPONSE", "ok"), row(2, "SYSTEM", "SYSTEM_MESSAGE", notice)]);
        let entries = read(&text_log, Some(at(1, 1)));
        assert_eq!(entries.len(), 1);
        assert_eq!(text(&entries[0]), (Role::System, "task done"));
    }

    #[test]
    fn our_own_hook_injections_are_not_mirrored_back() {
        let injected = |body: &str| {
            format!("<SYSTEM_MESSAGE>\nThe following system message was injected by a PreInvocation hook:\n{body}\n</SYSTEM_MESSAGE>")
        };
        let text_log = log(&[
            row(0, "SYSTEM_SDK", "SYSTEM_MESSAGE", &injected("[Drift from 1a2b]: hi")),
            row(1, "SYSTEM_SDK", "SYSTEM_MESSAGE", &injected("[kaijutsu-mcp mirror error] no")),
            row(2, "SYSTEM_SDK", "SYSTEM_MESSAGE", &injected("kaijutsu: hook work exceeded 2.5s")),
            row(3, "SYSTEM_SDK", "SYSTEM_MESSAGE", &injected("another tool speaking")),
        ]);
        assert_eq!(read(&text_log, None).iter().map(|e| e.pos).collect::<Vec<_>>(), [at(3, 0)]);
    }

    #[test]
    fn a_checkpoint_is_a_notice() {
        let entries = read(&log(&[row(0, "SYSTEM", "CHECKPOINT", "summary so far")]), None);
        assert_eq!(text(&entries[0]), (Role::System, "Context checkpoint:\nsummary so far"));
    }

    #[test]
    fn a_partial_last_line_waits_and_a_corrupt_line_is_reported() {
        let mut partial = log(&[user(0, "one")]);
        partial.push_str("{\"step_index\": 1, \"source\": \"MOD");
        let found = AgyLog.entries_after(&partial, None).unwrap();
        assert_eq!((found.entries.len(), found.warnings.len()), (1, 0));

        let corrupt = format!("{}half a row\n{}", log(&[user(0, "one")]), log(&[user(1, "two")]));
        let found = AgyLog.entries_after(&corrupt, None).unwrap();
        assert_eq!((found.entries.len(), found.warnings.len()), (2, 1));
    }

    #[test]
    fn a_corrupt_line_ends_the_pairing_of_the_calls_before_it() {
        let call = json!({"step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE",
            "tool_calls": [{"name": "a", "args": {}}]});
        let text_log = format!("{}half a row\n{}", log(&[call]), log(&[row(2, "MODEL", "GENERIC", "whose?")]));
        let entries = read(&text_log, None);
        assert_eq!(text(&entries[1]).0, Role::System, "a result that may answer another call is not paired");
    }

    fn calls(step: u64, names: &[&str]) -> Value {
        let calls: Vec<_> = names.iter().map(|name| json!({"name": name, "args": {}})).collect();
        json!({"step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "tool_calls": calls})
    }

    fn answered(entry: &Entry) -> (&str, bool) {
        let Body::ToolResult { call, is_error, .. } = &entry.body else { panic!("not a result: {entry:?}") };
        let Body::ToolCall { name, .. } = &call.body else { panic!("not a call") };
        (name, *is_error)
    }

    #[test]
    fn a_typed_result_answers_the_call_its_type_names() {
        let entries = read(&log(&[calls(0, &["view_file", "run_command"]), row(1, "MODEL", "RUN_COMMAND", "out")]), None);
        assert_eq!(answered(&entries[2]), ("run_command", false));
        for (kind, name) in [("VIEW_FILE", "view_file"), ("GREP_SEARCH", "grep_search"), ("LIST_DIRECTORY", "list_dir"),
            ("CODE_ACTION", "replace_file_content"), ("CODE_ACTION", "write_to_file")]
        {
            let entries = read(&log(&[calls(0, &["other", name]), row(1, "MODEL", kind, "out")]), None);
            assert_eq!(answered(&entries[2]).0, name, "{kind}");
        }
    }

    #[test]
    fn a_result_no_call_can_take_is_still_shown() {
        for (kind, text_log) in [
            ("GENERIC", log(&[row(0, "MODEL", "GENERIC", "lost")])),
            ("VIEW_FILE", log(&[calls(0, &["run_command"]), row(1, "MODEL", "VIEW_FILE", "lost")])),
        ] {
            let entries = read(&text_log, None);
            let (role, shown) = text(entries.last().unwrap());
            assert_eq!(role, Role::System);
            assert!(shown.contains(kind) && shown.contains("lost"), "{shown}");
        }
    }

    #[test]
    fn an_error_message_answers_the_call_that_is_waiting() {
        let error = json!({"step_index": 1, "source": "SYSTEM", "type": "ERROR_MESSAGE", "status": "DONE",
            "error": "bad args", "content": "problem parsing the tool call"});
        let entries = read(&log(&[calls(0, &["view_file"]), error.clone()]), None);
        assert_eq!(answered(&entries[1]), ("view_file", true));
        assert_eq!(text(&read(&log(&[error]), None)[0]).0, Role::System);
    }

    #[test]
    fn a_row_that_arrives_late_is_offered_again_behind_the_cursor() {
        let text_log = log(&[user(0, "one"), row(2, "MODEL", "PLANNER_RESPONSE", "two"), user(1, "late")]);
        let entries = read(&text_log, Some(at(2, 1)));
        assert_eq!(entries.iter().map(|e| e.pos).collect::<Vec<_>>(), [at(1, 0)]);
    }

    #[test]
    fn a_log_that_ends_before_the_cursor_is_an_error() {
        let got = AgyLog.entries_after(&log(&[user(0, "new")]), Some(at(9, 0)));
        assert_eq!(got.unwrap_err(), LogError::Backwards { cursor: 9, last: 0 });
    }
}
