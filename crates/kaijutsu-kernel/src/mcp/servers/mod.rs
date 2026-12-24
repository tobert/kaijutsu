//! Virtual in-process MCP servers for kernel builtins (§4, D-01).
//!
//! Each server holds kernel state (BlockStore, caches, DriftRouter) as struct
//! fields and exposes tools via `McpServerLike`. Phase 1 M2 builds these as
//! **delegating wrappers** over the existing `block_tools` / `file_tools`
//! engine bodies — schemars-derived schemas on the MCP surface, preserved
//! logic below. M5 will inline the bodies and delete the old engines.
//!
//! Rationale for the delegating-wrapper approach: lifting ~3000 LOC of engine
//! bodies into this module verbatim before the old paths are removed doubles
//! up code in the tree during M2–M4 and multiplies the risk of divergent
//! behavior. Delegation yields identical behavior with a single source of
//! truth until M5 deletes the old engines and inlines the bodies here.

pub mod adapter;
pub mod shell_operations;
pub mod bindings_builtin;
pub mod block;
pub mod console;
pub mod external;
pub mod file;
pub mod hooks_builtin;
mod http_origin;
pub mod kernel_info;
pub mod notes;
#[cfg(test)]
mod perform;
pub mod policy_admin;
pub mod resources_builtin;
pub mod shell;
pub mod shell_check;
pub mod tasks;
pub mod tool_search;
pub mod turn;

pub use shell_operations::ShellOperationsServer;
pub use bindings_builtin::BuiltinBindingsServer;
pub use block::{BlockToolsServer, ImageStore};
pub use console::BuiltinConsoleServer;
pub use external::{ElicitationResponder, ExternalMcpServer, McpServerConfig, McpTransport};
pub use file::FileToolsServer;
pub use hooks_builtin::BuiltinHooksServer;
pub use kernel_info::KernelInfoServer;
pub use policy_admin::BuiltinPolicyServer;
pub use resources_builtin::BuiltinResourcesServer;
pub use shell::ShellServer;
pub use shell_check::ShellCheckServer;
pub use tasks::BuiltinTasksServer;
pub use tool_search::BuiltinToolSearchServer;
pub use turn::BuiltinTurnServer;
