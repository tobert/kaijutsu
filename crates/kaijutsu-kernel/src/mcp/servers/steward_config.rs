//! Fixture-only prototype. No kernel registration, grant, or apply path.

use async_trait::async_trait;
use kaijutsu_types::PrincipalId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::block_store::DbHandle;
use crate::kernel_db::{KernelDb, KernelDbError};
use crate::kernel_db::steward_config::{Defaults, MAX_MODEL_ID_BYTES, ModelKey, PAGE_SIZE};
use crate::mcp::schema::tool_input_schema;
use crate::mcp::{
    CallContext, Capability, ContextToolBinding, InstanceId, KernelCallParams, KernelTool,
    KernelToolResult, McpError, McpResult, McpServerLike, ServerNotification,
};

const INSTANCE: &str = "builtin.steward_config";
const READ: &str = "config_read";
const EDIT: &str = "config_edit";

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Target {
    /// Stored token defaults for one existing model, not a character's effective settings.
    ModelDefaults {
        /// Exact backend UUID from config_read discovery. A backend label is not an ID.
        #[schemars(with = "String")]
        backend_id: kaijutsu_types::BackendId,
        /// Exact model ID from discovery, at most 192 printable ASCII bytes.
        #[schemars(length(min = 1, max = 192))]
        model_id: String,
    },
}

impl Target {
    fn key(&self) -> Result<ModelKey<'_>, PreviewError> {
        let Self::ModelDefaults { backend_id, model_id } = self;
        if model_id.trim().is_empty() || model_id.len() > MAX_MODEL_ID_BYTES
            || !model_id.bytes().all(|b| matches!(b, b' '..=b'~'))
        {
            return Err("model ID must contain 1 to 192 printable ASCII bytes and not be blank".into());
        }
        Ok((*backend_id, model_id.as_str()))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum ReadParams {
    /// List up to eight model targets at a time, in backend UUID and model ID order.
    /// Only stored model rows with supported IDs are listed. An unavailable label is null.
    Discover {
        /// Omit for the first page. To continue, pass next_after from the prior page.
        #[serde(default)]
        after: Option<Target>,
    },
    /// Read one exact target's defaults and revision. Null means unknown or unset, not zero.
    Read { target: Target },
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "field", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    /// Set the default maximum response tokens, including reasoning. Does not clear an override.
    MaxTokens {
        /// Positive token count, below a known context window and above any stored thinking budget.
        #[schemars(range(min = 1))]
        value: i64,
    },
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditParams {
    /// Exact target from config_read.
    target: Target,
    /// 64 lowercase hex digits from config_read for this target's displayed fields.
    /// Not an approval or apply token.
    #[schemars(length(min = 64, max = 64))]
    revision: String,
    /// The single model default to preview.
    change: Change,
}

// Keep raw SQL and serde errors (which can echo untrusted data) out of tool results.
struct PreviewError(&'static str);

impl From<&'static str> for PreviewError {
    fn from(message: &'static str) -> Self { Self(message) }
}

impl From<KernelDbError> for PreviewError {
    fn from(_: KernelDbError) -> Self { Self("the configuration database could not be read") }
}

struct StewardConfig {
    instance: InstanceId,
    notifications: broadcast::Sender<ServerNotification>,
    db: DbHandle,
    steward: PrincipalId,
}

impl StewardConfig {
    fn new(db: DbHandle, steward: PrincipalId) -> Self {
        let (notifications, _) = broadcast::channel(1);
        Self { instance: InstanceId::new(INSTANCE), notifications, db, steward }
    }

    fn authorize(&self, db: &KernelDb, ctx: &CallContext) -> Result<ContextToolBinding, PreviewError> {
        let denied = "this tool requires the configured Steward performer in its own live context";
        if ctx.inv.actor_id != self.steward { return Err(denied.into()); }
        let context = ctx.inv.context_id.ok_or(denied)?;
        if !db.get_context(context)?.is_some_and(|row| !row.is_archived() && row.concluded_at.is_none()
            && row.performer == Some(self.steward))
            || !db.get_character(self.steward)?.is_some_and(|row| !row.root && row.retired_at.is_none())
        {
            return Err(denied.into());
        }
        db.get_context_binding(context)?.filter(|binding| binding.allows(&Capability::Catalog))
            .ok_or_else(|| "this context needs effective catalog".into())
    }

    fn read(db: &KernelDb, params: ReadParams) -> Result<Value, PreviewError> {
        match params {
            ReadParams::Discover { after } => {
                let after = after.as_ref().map(Target::key).transpose()?;
                let mut rows = db.steward_model_targets(after)?;
                let more = rows.len() > PAGE_SIZE;
                rows.truncate(PAGE_SIZE);
                let models: Vec<_> = rows.into_iter().map(|row| json!({
                    "target": Target::ModelDefaults { backend_id: row.backend_id, model_id: row.model_id },
                    "backend_label": row.backend_label,
                })).collect();
                let next_after = more.then(|| &models[PAGE_SIZE - 1]["target"]);
                Ok(json!({"models": models, "next_after": next_after}))
            }
            ReadParams::Read { target } => {
                let (label, defaults, revision) = snapshot(db, &target)?;
                Ok(json!({"target":target, "backend_label":label, "revision":revision, "defaults":defaults}))
            }
        }
    }

    fn edit(db: &KernelDb, params: EditParams) -> Result<Value, PreviewError> {
        let EditParams { target, revision, change: Change::MaxTokens { value } } = params;
        if revision.len() != 64 || !revision.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err("use the revision returned by config_read for this target".into());
        }
        let (label, before, current) = snapshot(db, &target)?;
        if current != revision {
            return Err("the target or its snapshot changed; run config_read and review the current defaults".into());
        }
        if value <= 0 { return Err("max_tokens must be a positive token count".into()); }
        let window = before.context_window.ok_or("the context window is unknown; no change was proposed")?;
        if value >= window { return Err("max_tokens must leave room for input within the context window".into()); }
        if before.thinking_budget.is_some_and(|budget| value <= budget) {
            return Err("max_tokens must be greater than the stored thinking budget".into());
        }
        if before.max_tokens == Some(value) { return Err("max_tokens is already set to this value".into()); }
        let after = Defaults { max_tokens: Some(value), ..before };
        Ok(json!({"status":"preview_only", "target":target, "backend_label":label,
            "revision":revision, "before":before, "after":after}))
    }
}

fn snapshot(db: &KernelDb, target: &Target) -> Result<(Option<String>, Defaults, String), PreviewError> {
    let (label, defaults) = db.steward_model_defaults(target.key()?)?
        .ok_or("no existing model defaults for this target; run config_read discovery")?;
    // This revision compares the projected content, not the row's history or permissions.
    let canonical = json!(["steward_model_defaults_v1", target, label, defaults]);
    let revision = format!("{:x}", Sha256::digest(canonical.to_string().as_bytes()));
    Ok((label, defaults, revision))
}

#[async_trait]
impl McpServerLike for StewardConfig {
    fn instance_id(&self) -> &InstanceId { &self.instance }

    async fn list_tools(&self, ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        let Ok(binding) = self.authorize(&self.db.lock(), ctx) else { return Ok(vec![]); };
        // Some providers require a root object type even if every branch is an object.
        let mut read_schema = tool_input_schema::<ReadParams>();
        read_schema["type"] = json!("object");
        Ok([
            KernelTool {
                instance: self.instance.clone(), name: READ.into(),
                description: Some("Discover existing models or read their stored token defaults. \
                    Returns a page with next_after, or one target with defaults and revision. \
                    No files or credentials.".into()),
                input_schema: read_schema,
            },
            KernelTool {
                instance: self.instance.clone(), name: EDIT.into(),
                description: Some("Preview one model's max_tokens change against its config_read revision. \
                    Returns before and after defaults, or why no preview was made. Nothing is written or \
                    submitted for approval. A preview does not check eligibility to apply or provider limits.".into()),
                input_schema: tool_input_schema::<EditParams>(),
            },
        ].into_iter().filter(|tool| binding.allows_tool(&self.instance, &tool.name)).collect())
    }

    async fn call_tool(&self, params: KernelCallParams, ctx: &CallContext, cancel: CancellationToken) -> McpResult<KernelToolResult> {
        if cancel.is_cancelled() { return Err(McpError::Cancelled); }
        let db = self.db.lock();
        let binding = match self.authorize(&db, ctx) {
            Ok(binding) => binding,
            Err(PreviewError(reason)) => return Ok(KernelToolResult::error_text(reason)),
        };
        if !binding.allows_tool(&self.instance, &params.tool) {
            return Err(McpError::CapabilityDenied { instance: self.instance.clone(), tool: params.tool });
        }
        let invalid = |_| PreviewError("invalid params; use only the fields and values in the tool schema");
        let output = match params.tool.as_str() {
            READ => serde_json::from_value::<ReadParams>(params.arguments).map_err(invalid).and_then(|args| Self::read(&db, args)),
            EDIT => serde_json::from_value::<EditParams>(params.arguments).map_err(invalid).and_then(|args| Self::edit(&db, args)),
            _ => return Err(McpError::ToolNotFound { instance: self.instance.clone(), tool: params.tool }),
        };
        Ok(match output {
            Ok(output) => KernelToolResult { structured: Some(output.clone()), ..KernelToolResult::text(output.to_string()) },
            Err(PreviewError(reason)) => KernelToolResult::error_text(reason),
        })
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notifications.subscribe()
    }
}

mod tests;
