//! `ExecResult`: the result shape of the engine bodies behind the builtin
//! virtual MCP servers (`block_tools/`, `file_tools/`). They take the same
//! `mcp::CallContext` the broker passes to every tool call.

mod classify;
pub(crate) mod commit;
mod provider;
pub use classify::{ProgramTarget, classify_bound_program, classify_planned};
pub use provider::{Binding, ProviderCommand, ProviderInfo, ReconcileNotice, Registry, RemoteNodeHeartbeat, RunError};

/// Result of an engine call. Mirrors the shape the virtual-server adapter
/// needs to translate into a `KernelToolResult`.
#[derive(Debug, Clone)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub success: bool,
    pub output: Option<kaijutsu_types::OutputData>,
}

impl ExecResult {
    pub fn success(stdout: impl Into<String>) -> Self {
        Self {
            stdout: stdout.into(),
            stderr: String::new(),
            exit_code: 0,
            success: true,
            output: None,
        }
    }

    pub fn failure(exit_code: i32, stderr: impl Into<String>) -> Self {
        Self {
            stdout: String::new(),
            stderr: stderr.into(),
            exit_code,
            success: false,
            output: None,
        }
    }
}
