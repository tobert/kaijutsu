//! MCP-centric tool system.
//!
//! This module is the kernel's one tool-dispatch path: every tool, builtin or
//! external, speaks `McpServerLike` and every call goes through the `Broker`.

pub mod binding;
pub mod broker;
pub mod coalescer;
pub mod context;
pub mod context_servers;
pub mod error;
pub mod external_registry;
pub mod hook_persist;
pub mod hook_table;
pub mod hooks_builtin;
pub mod hook_wire;
pub mod loaded;
pub mod oauth;
pub mod oauth_store;
pub mod policy;
pub mod schema;
pub mod server_like;
pub mod servers;
pub mod toml;
pub mod tool_rank;
pub mod types;

pub use binding::{Capability, ContextToolBinding, ResolvedName};
pub use broker::{Broker, ShellHookVerdict};
pub use coalescer::{CoalescePolicy, NotificationCoalescer};
pub use external_registry::{
    ExternalMcpReconcileReport, external_instance_id, reconcile_external_mcp_servers,
};
pub use oauth::{McpOAuthConfig, McpOAuthRegistry, McpOAuthStatus};
pub use toml::{McpConfigLoad, ServerCatalog, load_mcp_config_toml};
pub(crate) use toml::server_name_usable;
pub use context::{CallContext, TraceContext};
pub use context_servers::{
    ContextMcpError, ContextMcpServerSpec, ContextMcpServers, context_instance_id,
};
pub use error::{HookId, McpError, McpResult, PolicyError};
pub use hook_table::{
    AskSpec, GlobPattern, Hook, HookAction, HookBody, HookEntry, McpHookPhase, HookTable,
    HookTables, LogSpec,
};
pub use hooks_builtin::{BuiltinHookRegistry, NoOpHook, TracingAuditHook};
pub use policy::InstancePolicy;
pub use server_like::{McpServerLike, ServerNotification};
pub use types::{
    ElicitationRequest, Health, InstanceId, KernelCallParams, KernelNotification,
    KernelReadResource, KernelResource, KernelResourceContents, KernelResourceList, KernelTool,
    KernelToolResult, LogLevel, NotifKind, ToolContent,
};
