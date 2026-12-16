//! The only interpreter entry point. No external functions, mounts or OS handlers.
use std::sync::{Arc, Weak};
use std::time::Duration;

use kaish_kernel::{ExecContext, Tool, ast::Value, interpreter::ExecResult, tools::{ToolArgs, ToolCtx, ToolSchema}};
use crate::mcp::{Broker, InstanceId};
use kaijutsu_types::ContextId;

use super::INSTANCE;
use monty::{MontyRun, RunProgress};
use monty_types::{CompileOptions, DateTimeSource, MontyException, ObjectRef, OsPolicy, PrintWriter,
    RandomStart, ResourceLimits, ResourceTracker, SleepMode};
use serde_json::Value as Json;
use tokio::sync::Semaphore;

/// True when the process installed and armed `monty-alloc` (the lab only).
/// A server build never does, so memory is not bounded there.
pub fn memory_is_bounded() -> bool {
    monty_types::BASELINE_MEMORY.load(std::sync::atomic::Ordering::Relaxed) != usize::MAX
}

pub const MAX_BYTES: usize = 4096;
static ADMISSION: Semaphore = Semaphore::const_new(1);
// The lab processes requests serially. Its cancellation probe waits for
// admission rather than racing interpreter startup with a fixed sleep.
pub static STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn error(e: MontyException) -> String {
    format!("{:?}: {}", e.exc_type(), e.message().unwrap_or_default().chars().take(256).collect::<String>())
}

// Count visits, not unique objects. A shared or cyclic Python container must
// not expand into an unbounded tree while crossing the JSON boundary.
fn project(value: ObjectRef<'_>, depth: usize, left: &mut usize) -> Result<Json, String> {
    if depth > 6 || *left == 0 { return Err("result exceeds depth 6 or 128 values".into()); }
    *left -= 1;
    if let Some(n) = value.as_int() { return Ok(n.into()); }
    if let Some(b) = value.as_bool() { return Ok(b.into()); }
    if let Some(n) = value.as_float().filter(|n| n.is_finite()) { return Ok(n.into()); }
    if let Some(s) = value.as_str().filter(|s| s.len() <= MAX_BYTES) { return Ok(s.into()); }
    match value.type_name() {
        "list" | "tuple" => {
            let items = value.items().ok_or("expected a sequence")?;
            if items.len() > *left { return Err("too many result items".into()); }
            items.into_iter().map(|v| project(v, depth + 1, left)).collect::<Result<Vec<_>, _>>().map(Json::Array)
        }
        "dict" => {
            let mut object = serde_json::Map::new();
            for (key, item) in value.pairs().ok_or("expected a dictionary")? {
                let name = key.as_str().filter(|s| s.len() <= MAX_BYTES).ok_or("expected a short string key")?;
                object.insert(name.into(), project(item, depth + 1, left)?);
            }
            Ok(Json::Object(object))
        }
        _ => Err("expected a bounded JSON value (no null, non-finite floats or large integers)".into()),
    }
}

fn compute(python: String) -> Result<Json, String> {
    let vm = MontyRun::new(python, "guest.py", vec![], CompileOptions { source_scan_threshold: 0, ..Default::default() })
        .map_err(error)?.with_os_policy(OsPolicy {
            datetime: DateTimeSource::CallHost, random_start: RandomStart::CallHost,
            sleep: SleepMode::CallHost, ..Default::default()
        });
    let mut limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(100)).max_recursion_depth(32);
    // Monty counts memory through its allocator. Without `monty-alloc` as the
    // global allocator a `max_memory` is silently ignored, so set none rather
    // than imply a bound that is not there.
    if memory_is_bounded() { limits = limits.max_memory(8 * 1024 * 1024); }
    let RunProgress::Complete(result) = vm.start(vec![], ResourceTracker::new(limits), PrintWriter::Disabled)
        .map_err(error)? else { return Err("host requests are not allowed".into()) };
    let result = project(result.as_ref(), 0, &mut 128)?;
    if result.to_string().len() > MAX_BYTES { return Err("result exceeds 4096 JSON bytes".into()); }
    Ok(result)
}

struct Builtin { broker: Weak<Broker>, context: ContextId }

pub fn make(broker: Weak<Broker>, context: ContextId) -> Arc<dyn Tool> {
    Arc::new(Builtin { broker, context })
}

#[async_trait::async_trait]
impl Tool for Builtin {
    fn name(&self) -> &str { "monty" }
    fn schema(&self) -> ToolSchema {
        ToolSchema::new("monty", "Experimental Python subset. Read up to 4096 bytes of source from stdin; return the final expression as JSON.")
            .with_typed_substitution()
    }
    async fn execute(&self, args: ToolArgs, ctx: &mut dyn ToolCtx) -> ExecResult {
        let Some(broker) = self.broker.upgrade() else { return ExecResult::failure(1, "broker unavailable") };
        let Ok(binding) = broker.binding_checked(&self.context).await else { return ExecResult::failure(1, "binding unavailable") };
        if !binding.allows_tool(&InstanceId::new(INSTANCE), "monty")
            || !binding.allows_tool(&InstanceId::new("builtin.shell"), "shell") {
            return ExecResult::failure(1, "monty requires both the monty and shell tools");
        }
        let Some(ctx) = ctx.as_any_mut().downcast_mut::<ExecContext>() else { return ExecResult::failure(1, "not a contextual shell") };
        let Some(bytes) = ctx.take_stdin() else { return ExecResult::failure(2, "monty requires buffered stdin") };
        if !args.positional.is_empty() || !args.named.is_empty() || bytes.is_empty() || bytes.len() > MAX_BYTES {
            return ExecResult::failure(2, "monty takes only 1..4096 bytes of Python on stdin");
        }
        let Ok(python) = String::from_utf8(bytes) else { return ExecResult::failure(2, "expected UTF-8 Python") };
        let Ok(permit) = ADMISSION.try_acquire() else { return ExecResult::failure(1, "Monty is busy") };
        // Cancellation stops waiting, not a running VM. Retain admission in
        // the worker through compilation, execution and conversion.
        let cancel = ctx.cancel.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if cancel.is_cancelled() { return Err("cancelled".into()); }
            STARTED.notify_one();
            compute(python)
        });
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => ExecResult::failure(130, "monty cancelled"),
            result = worker => match result {
                Ok(Ok(data)) => ExecResult::success_data(Value::Json(data)),
                Ok(Err(reason)) => ExecResult::failure(1, reason),
                Err(_) => ExecResult::failure(1, "Monty worker failed"),
            },
        }
    }
}
