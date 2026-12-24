//! Provider request sensors: summary log (`record`) and opt-in `KJ_LLM_REQUEST_DUMP` body dump.
//!
//! Dumps run in a detached blocking task (`0700` dir, `0600` temp+rename files, media payloads
//! redacted) and log at most one warning per turn on write failure without failing requests.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kaijutsu_types::{ContextId, TurnId};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::llm::{ContentBlock, Message, MessageContent, Role, ToolDefinition};

/// Environment variable naming the dump directory.
pub const DUMP_ENV: &str = "KJ_LLM_REQUEST_DUMP";

/// Which send attempt a request is. Carried on `BuildOpts`.
#[derive(Debug, Clone)]
pub struct RequestTrace {
    pub context: ContextId,
    pub turn: TurnId,
    /// Model call number within the turn, from 1 (one per agentic-loop round).
    pub step: u32,
    /// Attempt number within the step, from 1; the turn's startup retry loop
    /// raises it.
    pub attempt: u32,
    /// Where to write dump files; `None` writes nothing.
    pub dump_dir: Option<PathBuf>,
    /// Set once a write failure has been logged for this turn; shared by every
    /// step's clone.
    warned: Arc<AtomicBool>,
}

impl RequestTrace {
    pub fn new(context: ContextId, turn: TurnId, step: u32, dump_dir: Option<PathBuf>) -> Self {
        Self { context, turn, step, attempt: 1, dump_dir, warned: Arc::new(AtomicBool::new(false)) }
    }

    /// The same turn at another step, on its first attempt.
    pub fn at_step(&self, step: u32) -> Self {
        Self { step, attempt: 1, ..self.clone() }
    }

    /// The same step at another attempt.
    pub fn at_attempt(&self, attempt: u32) -> Self {
        Self { attempt, ..self.clone() }
    }
}

/// The dump directory named by [`DUMP_ENV`], if set and non-empty.
pub fn dump_dir_from_env() -> Option<PathBuf> {
    std::env::var_os(DUMP_ENV).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The last user message that carries text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastUser {
    /// Index into the message list.
    pub index: usize,
    pub chars: usize,
    /// First 8 hex digits of the SHA-256 of the message text.
    pub hash: String,
}

/// Counts that identify a request without its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestSummary {
    pub messages: usize,
    /// Characters of system prompt, message text, tool input and tool output.
    pub total_chars: usize,
    /// Tool definitions offered on the request.
    pub tools: usize,
    /// Bytes of those definitions, each serialized as name, description, and
    /// input schema. Each provider frames them differently on the wire.
    pub tool_bytes: usize,
    pub last_user: Option<LastUser>,
}

/// Text of a message: text blocks only, joined as stored.
fn user_text(m: &Message) -> String {
    match &m.content {
        MessageContent::Text(t) => t.clone(),
        MessageContent::Blocks(bs) => bs
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
    }
}

fn block_chars(b: &ContentBlock) -> usize {
    match b {
        ContentBlock::Text { text } => text.chars().count(),
        ContentBlock::ToolUse { input, .. } => input.to_string().chars().count(),
        ContentBlock::ToolResult { content, .. } => content.chars().count(),
        ContentBlock::Reasoning { text, .. } => text.chars().count(),
        ContentBlock::Media { .. } | ContentBlock::Effort { .. } => 0,
        ContentBlock::HostedCall { raw, .. } | ContentBlock::HostedResult { raw, .. } => raw.block.to_string().chars().count(),
        ContentBlock::CitedText { text, .. } => text.chars().count(),
    }
}

pub fn hash8(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

fn tool_bytes(t: &ToolDefinition) -> usize {
    #[derive(Serialize)]
    struct Def<'a> {
        name: &'a str,
        description: &'a str,
        input_schema: &'a serde_json::Value,
    }
    serde_json::to_vec(&Def { name: &t.name, description: &t.description, input_schema: &t.input_schema })
        .map_or(0, |v| v.len())
}

pub fn summarize(system: Option<&str>, messages: &[Message], tools: &[ToolDefinition]) -> RequestSummary {
    let mut total = system.map_or(0, |s| s.chars().count());
    for m in messages {
        total += match &m.content {
            MessageContent::Text(t) => t.chars().count(),
            MessageContent::Blocks(bs) => bs.iter().map(block_chars).sum(),
        };
    }
    let last_user = messages.iter().enumerate().rev().find_map(|(index, m)| {
        if m.role != Role::User {
            return None;
        }
        let text = user_text(m);
        (!text.is_empty()).then(|| LastUser { index, chars: text.chars().count(), hash: hash8(&text) })
    });
    RequestSummary {
        messages: messages.len(),
        total_chars: total,
        tools: tools.len(),
        tool_bytes: tools.iter().map(tool_bytes).sum(),
        last_user,
    }
}

#[derive(Serialize)]
struct Header<'a> {
    context: String,
    turn: String,
    step: u32,
    attempt: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<u64>,
    provider: &'a str,
    model: &'a str,
    endpoint_host: &'a str,
    summary: SummaryJson,
}

#[derive(Serialize)]
struct SummaryJson {
    messages: usize,
    total_chars: usize,
    tools: usize,
    tool_bytes: usize,
    last_user_chars: Option<usize>,
    last_user_hash: Option<String>,
}

/// `YYYYMMDDTHHMMSS.mmmZ` for a Unix time in milliseconds.
pub(crate) fn utc_stamp(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

#[cfg_attr(not(test), allow(dead_code))]
fn file_name(ms: u64, t: &RequestTrace, provider: &str) -> String {
    file_name_with_decision(ms, t, provider, None)
}

fn file_name_with_decision(ms: u64, t: &RequestTrace, provider: &str, decision: Option<u64>) -> String {
    let provider: String = provider
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    match decision {
        Some(d) => format!(
            "{}-{}-{}-s{:03}-a{}-d{:03}-{}.json",
            utc_stamp(ms),
            t.context.short(),
            t.turn.short(),
            t.step,
            t.attempt,
            d,
            provider
        ),
        None => format!(
            "{}-{}-{}-s{:03}-a{}-{}.json",
            utc_stamp(ms),
            t.context.short(),
            t.turn.short(),
            t.step,
            t.attempt,
            provider
        ),
    }
}

/// Write `bytes` as `dir/name` whole: a private temp file, then a rename, so a
/// full disk leaves no truncated file under the final name.
fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let path = dir.join(name);
    let tmp = dir.join(format!(".{name}.tmp"));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}

/// Replace base64 media payloads in a dump copy with markers naming media
/// type, size and hash. Covers Anthropic `source.data`, Gemini `inlineData`,
/// and image/audio `data:` URLs.
fn elide_media(v: &mut serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            let media = map
                .get("media_type")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_b64 = map.get("type").and_then(Value::as_str) == Some("base64");
            if let (true, Some(Value::String(data))) = (is_b64, map.get_mut("data")) {
                *data = marker(media.as_deref().unwrap_or("unknown"), data);
            }
            if let Some(Value::Object(inline)) = map.get_mut("inlineData") {
                let media = inline
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(Value::String(data)) = inline.get_mut("data") {
                    *data = marker(media.as_deref().unwrap_or("unknown"), data);
                }
            }
            for child in map.values_mut() {
                elide_media(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(elide_media),
        Value::String(s) => {
            if let Some(rest) = s.strip_prefix("data:")
                && let Some((media, payload)) = rest.split_once(";base64,")
            {
                *s = marker(media, payload);
            }
        }
        _ => {}
    }
}

fn marker(media_type: &str, base64: &str) -> String {
    let kind = if media_type.starts_with("audio/") { "audio" } else { "image" };
    format!(
        "<{kind} elided: media_type={media_type} base64_chars={} sha256_8={}>",
        base64.chars().count(),
        hash8(base64)
    )
}

/// Log the request summary and, when the trace names a dump directory, write
/// the body in the background. `body` is the value serialized onto the wire;
/// the file holds a pretty-printed copy of it with media payloads elided. Never fails.
///
/// Returns the writer task when one was spawned (tests await it); the request
/// path ignores it.
#[allow(clippy::too_many_arguments)]
pub fn record<B: Serialize>(
    trace: Option<&RequestTrace>,
    provider: &str,
    model: &str,
    endpoint_url: &str,
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolDefinition],
    body: &B,
) -> Option<tokio::task::JoinHandle<()>> {
    record_inner(trace, None, provider, model, endpoint_url, system, messages, tools, body)
}

/// Log the request summary and, when the trace names a dump directory, write
/// the body in the background for one decision request. `decision` is a 1-based
/// sequence number so multiple decisions in the same `(step, attempt)`
/// millisecond write to non-colliding files.
#[allow(clippy::too_many_arguments)]
pub fn record_decision<B: Serialize>(
    trace: Option<&RequestTrace>,
    decision: u64,
    provider: &str,
    model: &str,
    endpoint_url: &str,
    system: Option<&str>,
    messages: &[Message],
    body: &B,
) -> Option<tokio::task::JoinHandle<()>> {
    record_inner(trace, Some(decision), provider, model, endpoint_url, system, messages, &[], body)
}

#[allow(clippy::too_many_arguments)]
fn record_inner<B: Serialize>(
    trace: Option<&RequestTrace>,
    decision: Option<u64>,
    provider: &str,
    model: &str,
    endpoint_url: &str,
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolDefinition],
    body: &B,
) -> Option<tokio::task::JoinHandle<()>> {
    let s = summarize(system, messages, tools);
    let (last_chars, last_hash) = match &s.last_user {
        Some(l) => (Some(l.chars), Some(l.hash.clone())),
        None => (None, None),
    };
    let ctx = trace.map(|t| t.context.short());
    let turn = trace.map(|t| t.turn.short());
    tracing::info!(
        context = ctx.as_deref(),
        turn = turn.as_deref(),
        step = trace.map(|t| t.step),
        attempt = trace.map(|t| t.attempt),
        decision,
        provider,
        model,
        messages = s.messages,
        total_chars = s.total_chars,
        tools = s.tools,
        tool_bytes = s.tool_bytes,
        last_user_chars = last_chars,
        last_user_hash = last_hash.as_deref(),
        "llm request"
    );

    let t = trace?;
    let dir = t.dump_dir.clone()?;
    let warn = {
        let t = t.clone();
        let dir = dir.clone();
        move |e: &dyn std::fmt::Display| {
            if !t.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(dir = %dir.display(), error = %e, "{DUMP_ENV}: request dump failed; the request proceeds");
            }
        }
    };
    let mut body = match serde_json::to_value(body) {
        Ok(v) => v,
        Err(e) => {
            warn(&e);
            return None;
        }
    };
    let host = reqwest::Url::parse(endpoint_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    let (provider, model, t) = (provider.to_owned(), model.to_owned(), t.clone());
    let work = move || {
        elide_media(&mut body);
        let header = Header {
            context: t.context.to_hex(),
            turn: t.turn.to_hex(),
            step: t.step,
            attempt: t.attempt,
            decision,
            provider: &provider,
            model: &model,
            endpoint_host: &host,
            summary: SummaryJson {
                messages: s.messages,
                total_chars: s.total_chars,
                tools: s.tools,
                tool_bytes: s.tool_bytes,
                last_user_chars: last_chars,
                last_user_hash: last_hash,
            },
        };
        let result = serde_json::to_vec_pretty(&serde_json::json!({ "header": header, "body": body }))
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_file(&dir, &file_name_with_decision(kaijutsu_types::now_millis(), &t, &provider, decision), &bytes));
        if let Err(e) = result {
            warn(&e);
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Some(handle.spawn_blocking(work)),
        Err(_) => {
            work();
            None
        }
    }
}


/// Wait for `n` finished dump files in `dir`; for tests that cannot hold the
/// writer task's handle.
#[cfg(test)]
pub(crate) async fn wait_for_files(dir: &Path, n: usize) -> Vec<PathBuf> {
    for _ in 0..200 {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .map(|d| d.map(|e| e.unwrap().path()).filter(|p| !p.file_name().unwrap().to_string_lossy().ends_with(".tmp")).collect())
            .unwrap_or_default();
        if v.len() >= n {
            v.sort();
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no {n} dump file(s) in {}", dir.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::Mutex;

    fn trace(dir: Option<PathBuf>) -> RequestTrace {
        RequestTrace::new(ContextId::new(), TurnId::new(), 3, dir)
    }

    fn files(dir: &Path) -> Vec<PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        v.sort();
        v
    }

    #[test]
    fn the_dump_holds_the_exact_body_and_no_secret() {
        let tmp = tempfile::tempdir().unwrap();
        let t = trace(Some(tmp.path().join("nested/dumps")));
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "let's do a thing"}]});
        let msgs = vec![Message::user("let's do a thing")];
        // The key rides only in the endpoint userinfo and a header-ish URL
        // query: neither may reach the file.
        record(Some(&t), "alibaba", "m", "https://user:sk-SECRET-123@dashscope.example/v1?key=sk-SECRET-123", None, &msgs, &[], &body);
        let f = files(&tmp.path().join("nested/dumps"));
        assert_eq!(f.len(), 1);
        let text = std::fs::read_to_string(&f[0]).unwrap();
        assert!(!text.contains("sk-SECRET-123"), "secret leaked: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["body"], body);
        let h = &v["header"];
        assert_eq!(h["context"], t.context.to_hex());
        assert_eq!(h["turn"], t.turn.to_hex());
        assert_eq!(h["step"], 3);
        assert_eq!(h["provider"], "alibaba");
        assert_eq!(h["model"], "m");
        assert_eq!(h["endpoint_host"], "dashscope.example");
        assert_eq!(h["summary"]["last_user_chars"], 16);
        let keys: Vec<_> = h.as_object().unwrap().keys().cloned().collect();
        assert!(!keys.iter().any(|k| k.contains("auth") || k.contains("key")), "{keys:?}");
    }

    #[cfg(unix)]
    #[test]
    fn the_dump_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        record(Some(&trace(Some(tmp.path().to_path_buf()))), "p", "m", "http://h/", None, &[], &[], &json!({}));
        let mode = std::fs::metadata(&files(tmp.path())[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn file_names_sort_by_time_and_name_their_request() {
        let t = trace(None);
        let a = file_name(1_760_000_000_123, &t, "open/ai");
        let b = file_name(1_760_000_000_124, &t, "open/ai");
        assert!(a < b);
        assert_eq!(
            a,
            format!("20251009T085320.123Z-{}-{}-s003-a1-open_ai.json", t.context.short(), t.turn.short())
        );
        assert_eq!(utc_stamp(0), "19700101T000000.000Z");
        assert_eq!(utc_stamp(951_782_400_000), "20000229T000000.000Z");
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_dump_dir_does_not_fail_the_request() {
        // A regular file where the directory should be.
        let tmp = tempfile::tempdir().unwrap();
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let t = trace(Some(blocker.join("sub")));
        record(Some(&t), "p", "m", "http://h/", None, &[], &[], &json!({}));
        assert!(t.warned.load(Ordering::Relaxed), "the failure is reported");
        // A second step of the same turn does not warn again: the flag is shared.
        assert!(t.at_step(4).warned.load(Ordering::Relaxed));
        record(Some(&t.at_step(4)), "p", "m", "http://h/", None, &[], &[], &json!({}));
    }

    #[test]
    fn summary_counts_chars_not_bytes_and_hashes_the_last_user_text() {
        let msgs = vec![
            Message::user("first"),
            Message::assistant("ok"),
            Message::user("let's do a 日本語"),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: "abc".into(),
                is_error: false,
            }]),
        ];
        let s = summarize(Some("sys"), &msgs, &[]);
        assert_eq!(s.messages, 4);
        assert_eq!(s.total_chars, 3 + 5 + 2 + 14 + 3);
        // The tool-result-only message has no text; the last user text is #2.
        let last = s.last_user.unwrap();
        assert_eq!((last.index, last.chars), (2, 14));
        assert_eq!(last.hash, hash8("let's do a 日本語"));
        // SHA-256("abc") starts ba7816bf: pins the hash function.
        assert_eq!(hash8("abc"), "ba7816bf");
    }

    fn tool(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: description.into(),
            input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        }
    }

    #[test]
    fn summary_counts_tools_and_their_definition_bytes() {
        let tools = vec![tool("shell", "Run kaish."), tool("tool_search", "Find a bound tool. 日本")];
        let s = summarize(None, &[], &tools);
        assert_eq!(s.tools, 2);
        let expected: usize = tools
            .iter()
            .map(|t| serde_json::to_vec(&json!({"name": t.name, "description": t.description, "input_schema": t.input_schema})).unwrap().len())
            .sum();
        assert_eq!(s.tool_bytes, expected);
        // Bytes, not chars: the multibyte description counts every byte.
        assert!(s.tool_bytes > tools.iter().map(|t| t.description.chars().count()).sum::<usize>());
        assert_eq!(summarize(None, &[], &[]).tool_bytes, 0);
    }

    #[test]
    fn the_info_line_and_dump_header_carry_the_tool_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let tools = vec![tool("shell", "Run kaish.")];
        let line = capture_log(|| {
            record(Some(&trace(Some(tmp.path().to_path_buf()))), "p", "m", "http://h/", None, &[], &tools, &json!({}));
        });
        let bytes = summarize(None, &[], &tools).tool_bytes;
        assert!(line.contains("tools=1") && line.contains(&format!("tool_bytes={bytes}")), "{line}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&files(tmp.path())[0]).unwrap()).unwrap();
        assert_eq!(v["header"]["summary"]["tools"], 1);
        assert_eq!(v["header"]["summary"]["tool_bytes"], bytes);
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Buf {
            self.clone()
        }
    }

    /// Run `f` under a scoped subscriber and return what it logged.
    fn capture_log(f: impl Fn()) -> String {
        crate::test_logs::pin_interest();
        let buf = Buf::default();
        let sub = tracing_subscriber::fmt().with_writer(buf.clone()).with_ansi(false).finish();
        tracing::subscriber::with_default(sub, f);
        String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn the_info_line_carries_counts_and_hash_but_no_text() {
        let msgs = vec![Message::user("let's do a thing")];
        let line = capture_log(|| {
            record(Some(&trace(None)), "alibaba", "qwen", "http://h/", None, &msgs, &[], &json!({}));
        });
        assert!(line.contains("llm request"), "{line}");
        assert!(line.contains("last_user_chars=16"), "{line}");
        assert!(line.contains(&format!("last_user_hash=\"{}\"", hash8("let's do a thing"))), "{line}");
        assert!(line.contains("total_chars=16") && line.contains("messages=1"), "{line}");
        assert!(!line.contains("let's do a"), "message text leaked: {line}");
    }

    /// `BuildOpts` sits by value in every provider stream future, and
    /// `kj::context::tests::a_root_cwd_is_accepted_with_a_warning` runs near
    /// the 2 MB test-thread stack limit: growing it by the trace's ~80 bytes
    /// overflowed that test. The trace must stay one pointer.
    #[test]
    fn the_trace_on_build_opts_stays_pointer_sized() {
        use crate::llm::stream::BuildOpts;
        let field = std::mem::size_of::<Option<Arc<RequestTrace>>>();
        assert_eq!(field, std::mem::size_of::<usize>());
        let opts: BuildOpts = BuildOpts::new("m", 4096);
        assert_eq!(std::mem::size_of_val(&opts.trace), field);
    }

    #[test]
    fn images_are_elided_in_the_dump_copy_only() {
        let tmp = tempfile::tempdir().unwrap();
        let big = "QUJD".repeat(50_000);
        let body = json!({"messages": [
            {"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": big}},
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{big}")}},
                {"type": "text", "text": "keep me"}
            ]}
        ]});
        let before = body.to_string();
        record(Some(&trace(Some(tmp.path().to_path_buf()))), "p", "m", "http://h/", None, &[], &[], &body);
        assert_eq!(body.to_string(), before, "the wire value is untouched");
        let text = std::fs::read_to_string(&files(tmp.path())[0]).unwrap();
        assert!(text.len() < 2_000, "payload leaked: {} bytes", text.len());
        let v: Value = serde_json::from_str(&text).unwrap();
        let parts = &v["body"]["messages"][0]["content"];
        let want = format!("<image elided: media_type=image/png base64_chars=200000 sha256_8={}>", hash8(&big));
        assert_eq!(parts[0]["source"]["data"], want);
        assert_eq!(parts[0]["source"]["media_type"], "image/png");
        assert_eq!(
            parts[1]["image_url"]["url"],
            format!("<image elided: media_type=image/jpeg base64_chars=200000 sha256_8={}>", hash8(&big))
        );
        assert_eq!(parts[2]["text"], "keep me");
    }

    #[test]
    fn audio_is_elided_in_the_dump_copy_only() {
        let tmp = tempfile::tempdir().unwrap();
        let payload = "UklGRg==";
        let body = json!({"clip": format!("data:audio/wav;base64,{payload}"),
            "inlineData": {"mimeType": "audio/wav", "data": payload}});
        record(Some(&trace(Some(tmp.path().to_path_buf()))), "p", "m", "http://h/", None, &[], &[], &body);
        assert_eq!(body["inlineData"]["data"], payload);
        let text = std::fs::read_to_string(&files(tmp.path())[0]).unwrap();
        assert!(!text.contains(payload));
        assert_eq!(text.matches("<audio elided: media_type=audio/wav").count(), 2);
    }

    #[test]
    fn a_retry_gets_its_own_file_and_line() {
        let tmp = tempfile::tempdir().unwrap();
        let t = trace(Some(tmp.path().to_path_buf()));
        record(Some(&t.at_attempt(1)), "p", "m", "http://h/", None, &[], &[], &json!({}));
        record(Some(&t.at_attempt(2)), "p", "m", "http://h/", None, &[], &[], &json!({}));
        let names: Vec<String> =
            files(tmp.path()).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.iter().any(|n| n.contains("-s003-a1-")), "{names:?}");
        assert!(names.iter().any(|n| n.contains("-s003-a2-")), "{names:?}");
        assert!(names.iter().all(|n| !n.ends_with(".tmp")));
        let v: Value = serde_json::from_slice(&std::fs::read(&files(tmp.path())[1]).unwrap()).unwrap();
        assert!(v["header"]["attempt"] == 1 || v["header"]["attempt"] == 2);
        // A new step starts again at attempt 1.
        assert_eq!(t.at_attempt(2).at_step(4).attempt, 1);
    }

    #[test]
    fn the_info_line_names_the_attempt() {
        let line = capture_log(|| {
            record(Some(&trace(None).at_attempt(2)), "p", "m", "http://h/", None, &[], &[], &json!({}));
        });
        assert!(line.contains("attempt=2") && line.contains("step=3"), "{line}");
    }

    #[cfg(unix)]
    #[test]
    fn the_dir_is_0700_and_a_failed_write_leaves_no_partial_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a/b");
        write_file(&dir, "x.json", b"{}").unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        // The final name exists already: the rename target is a directory.
        std::fs::create_dir(dir.join("y.json")).unwrap();
        assert!(write_file(&dir, "y.json", b"{}").is_err());
        let left: Vec<_> = files(&dir).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert!(!left.iter().any(|n| n.ends_with(".tmp")), "{left:?}");
    }

    /// Under a runtime the file is written by a detached blocking task.
    #[tokio::test]
    async fn under_a_runtime_the_write_is_a_background_task() {
        let tmp = tempfile::tempdir().unwrap();
        let h = record(Some(&trace(Some(tmp.path().to_path_buf()))), "p", "m", "http://h/", None, &[], &[], &json!({"a": 1}));
        h.expect("a task was spawned").await.unwrap();
        assert_eq!(files(tmp.path()).len(), 1);
    }

    #[test]
    fn gemini_inline_data_is_elided_in_the_dump_copy_only() {
        let tmp = tempfile::tempdir().unwrap();
        let big = "QUJD".repeat(50_000);
        let body = json!({
            "contents": [{
                "role": "user",
                "parts": [
                    {"inlineData": {"mimeType": "image/png", "data": big}},
                    {"inlineData": {"data": big}},
                    {"text": "keep me"}
                ]
            }]
        });
        let before = body.to_string();
        record(Some(&trace(Some(tmp.path().to_path_buf()))), "gemini", "gemini-2.5", "http://h/", None, &[], &[], &body);
        assert_eq!(body.to_string(), before, "the wire value is untouched");
        let text = std::fs::read_to_string(&files(tmp.path())[0]).unwrap();
        assert!(text.len() < 2_000, "payload leaked: {} bytes", text.len());
        let v: Value = serde_json::from_str(&text).unwrap();
        let parts = &v["body"]["contents"][0]["parts"];
        assert_eq!(
            parts[0]["inlineData"]["data"],
            format!("<image elided: media_type=image/png base64_chars=200000 sha256_8={}>", hash8(&big))
        );
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
        assert_eq!(
            parts[1]["inlineData"]["data"],
            format!("<image elided: media_type=unknown base64_chars=200000 sha256_8={}>", hash8(&big))
        );
        assert_eq!(parts[2]["text"], "keep me");
    }

    #[tokio::test]
    async fn record_decision_writes_non_colliding_files_in_same_step_and_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let t = trace(Some(tmp.path().to_path_buf()));
        let mut handles = Vec::new();
        for seq in 1..=6u64 {
            if let Some(h) = record_decision(
                Some(&t),
                seq,
                "council",
                "gemma-4",
                "http://127.0.0.1:8080/",
                None,
                &[Message::user("hi")],
                &json!({"decision": seq}),
            ) {
                handles.push(h);
            }
        }
        for h in handles {
            h.await.unwrap();
        }
        let written = files(tmp.path());
        assert_eq!(written.len(), 6, "no collisions among concurrent decision dumps");
        let names: Vec<String> = written.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        for seq in 1..=6u64 {
            assert!(names.iter().any(|n| n.contains(&format!("-s003-a1-d{seq:03}-council.json"))), "{names:?}");
        }
        // File names lead with a millisecond stamp, so name order is not seq order.
        let mut seen: Vec<(u64, u64)> = written
            .iter()
            .map(|path| {
                let v: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                (v["header"]["decision"].as_u64().unwrap(), v["body"]["decision"].as_u64().unwrap())
            })
            .collect();
        seen.sort();
        assert_eq!(seen, (1..=6u64).map(|d| (d, d)).collect::<Vec<_>>());
    }
}
