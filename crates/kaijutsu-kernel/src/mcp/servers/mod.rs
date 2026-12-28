//! Virtual in-process MCP servers for kernel builtins.
//!
//! Each server holds kernel state (BlockStore, caches, DriftRouter) as struct
//! fields and exposes tools via `McpServerLike`, with schemars-derived schemas
//! on the MCP surface.

pub mod adapter;
pub mod shell_operations;
pub mod bindings_builtin;
pub mod block;
pub mod console;
pub mod external;
pub mod file;
mod http_origin;
pub mod kernel_info;
pub mod notes;
#[cfg(test)]
mod perform;
pub mod policy_admin;
pub mod resources_builtin;
pub mod shell;
pub mod shell_check;
#[cfg(test)]
mod steward_config;
pub mod tasks;
pub mod tool_search;
pub mod turn;

pub use shell_operations::ShellOperationsServer;
pub use bindings_builtin::BuiltinBindingsServer;
pub use block::{BlockToolsServer, ImageStore};
pub use console::BuiltinConsoleServer;
pub use external::{ElicitationResponder, ExternalMcpServer, McpServerConfig, McpTransport};
pub use file::FileToolsServer;
pub use kernel_info::KernelInfoServer;
pub use policy_admin::BuiltinPolicyServer;
pub use resources_builtin::BuiltinResourcesServer;
pub use shell::ShellServer;
pub use shell_check::ShellCheckServer;
pub use tasks::BuiltinTasksServer;
pub use tool_search::BuiltinToolSearchServer;
pub use turn::BuiltinTurnServer;
