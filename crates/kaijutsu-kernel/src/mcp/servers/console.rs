//! `BuiltinConsoleServer` — the `propose` tool of a person's console assist.
//!
//! The assist model can only ask. `propose` records one proposal for the
//! owner and ends the turn (`runtime/llm_stream.rs`, `PROPOSE_TOOL`); the
//! owner's `console_assist::decide` is the only thing that runs it
//! (`runtime/console_assist.rs`). Nothing here creates a context.
//!
//! The tool answers only a context registered as an assist context, performed
//! by its own actor, inside a turn the assist started, on an assist that is
//! not stopped. A context someone bound this instance to by hand does not
//! pass. `*` does not cover the instance (`binding::OPT_IN_INSTANCES`).

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult};
use crate::runtime::console_assist::{OP_CREATE_COLLABORATOR, PROPOSE_TOOL};

/// What to propose. One operation exists.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProposeOp {
    /// Make a new context performed by the template character, answering to
    /// the owner's console. It gets no prompt and starts no turn.
    CreateCollaborator {
        /// The new context's label: up to 48 ASCII letters, digits, `-`, `_`
        /// or `.`, naming no live context.
        label: String,
        /// The name of a live, ordinary persona whose setup the new context
        /// copies.
        template: String,
    },
}

/// Ask your owner to approve one operation.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposeParams {
    /// The operation to propose.
    pub op: ProposeOp,
}

pub struct BuiltinConsoleServer {
    instance_id: InstanceId,
    notif_tx: broadcast::Sender<ServerNotification>,
    kernel_db: std::sync::Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    /// Where the template's create scripts are read from, the tree the rc
    /// lifecycle reads.
    vfs: std::sync::Arc<crate::vfs::MountTable>,
}

impl BuiltinConsoleServer {
    pub const INSTANCE: &'static str = crate::runtime::console_assist::ASSIST_INSTANCE;

    pub fn new(
        kernel_db: std::sync::Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        vfs: std::sync::Arc<crate::vfs::MountTable>,
    ) -> Self {
        let (notif_tx, _) = broadcast::channel(1);
        Self { instance_id: InstanceId::new(Self::INSTANCE), notif_tx, kernel_db, vfs }
    }

    /// Record the proposal, or say why not. The template is checked and its
    /// create scripts pinned first, without the database lock, because the
    /// scripts are read through the VFS. The lock is then held from the
    /// assist checks through the insert, so two calls in one batch cannot both
    /// pass the one-per-turn check, and the template must still be the
    /// character that was pinned.
    async fn propose(&self, ctx: &CallContext, params: ProposeParams) -> Result<String, String> {
        let context = ctx.require_context().map_err(|e| e.to_string())?;
        if ctx.inv.turn.is_none() {
            return Err("propose works only inside a console assist turn".into());
        }
        let not_assist = || format!("{context} is not a console assist context; propose is not available here");
        let ProposeOp::CreateCollaborator { label, template } = params.op;
        {
            let db = self.kernel_db.lock();
            let row = db.console_assist_for_context(context).map_err(|e| e.to_string())?.ok_or_else(not_assist)?;
            let performer = db.get_context(context).map_err(|e| e.to_string())?.and_then(|c| c.performer);
            if performer != Some(row.actor) || ctx.inv.actor_id != row.actor {
                return Err(not_assist());
            }
            if row.stopped_at.is_some() {
                return Err("the assist is stopped; nothing was proposed".into());
            }
        }
        let pinned = crate::runtime::console_assist::pin_collaborator(&self.vfs, &self.kernel_db, &label, &template).await?;
        let db = self.kernel_db.lock();
        // The assist may have stopped or proposed while the scripts were read.
        let row = db.console_assist_for_context(context).map_err(|e| e.to_string())?.ok_or_else(not_assist)?;
        if row.stopped_at.is_some() {
            return Err("the assist is stopped; nothing was proposed".into());
        }
        if !db.console_proposals_for_epoch(context, row.epoch).map_err(|e| e.to_string())?.is_empty() {
            return Err("this turn already made a proposal; it ends after one".into());
        }
        // The label and the template are rechecked under this lock, so what is
        // stored is what the owner is shown.
        crate::runtime::console_assist::check_label(&db, &label)?;
        let now = crate::runtime::console_assist::resolve_template(&db, &template)?;
        if now.principal_id != pinned.principal_id || now.rc_dir != pinned.rc_dir {
            return Err(format!("character '{template}' changed while it was checked; propose again"));
        }
        let payload = serde_json::to_value(&pinned).map_err(|e| e.to_string())?;
        // Built from the checked values above and fixed words, never from
        // anything else the model wrote.
        let description = format!(
            "Create a context '{label}' performed by '{template}', answering to your console. \
             It gets no prompt and starts no turn."
        );
        let id = db.create_console_proposal(context, OP_CREATE_COLLABORATOR, &payload, &description)
            .map_err(|e| e.to_string())?;
        let owner = db.get_character(row.owner).ok().flatten().map(|c| c.name).unwrap_or_else(|| row.owner.short());
        Ok(format!("Proposal {id} is waiting for {owner}; this turn ends here."))
    }
}

#[async_trait]
impl McpServerLike for BuiltinConsoleServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.instance_id.clone(),
            name: PROPOSE_TOOL.to_string(),
            description: Some(
                "Ask your owner to approve one operation. You cannot run it yourself: the owner sees \
                 the proposal and allows or denies it, and your turn ends as soon as you propose. \
                 One proposal per turn."
                    .to_string(),
            ),
            input_schema: tool_input_schema::<ProposeParams>(),
        }])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        if params.tool != PROPOSE_TOOL {
            return Err(McpError::ToolNotFound { instance: self.instance_id.clone(), tool: params.tool });
        }
        let parsed: ProposeParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
        Ok(match self.propose(ctx, parsed).await {
            Ok(text) => KernelToolResult::text(text),
            Err(refusal) => KernelToolResult::error_text(format!("propose: {refusal}")),
        })
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}
