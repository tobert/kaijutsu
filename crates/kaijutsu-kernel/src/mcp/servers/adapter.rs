//! Adapters between MCP broker types and the internal call shape.
//!
//! Virtual MCP servers inline their execution logic directly.
//! This module bridges `ExecResult` → `KernelToolResult` (collapsing onto the
//! D-28 `is_error` channel).

use crate::execution::ExecResult;

use super::super::types::{KernelToolResult, ToolContent};

/// Translate an engine `ExecResult` to a `KernelToolResult`. `success = false`
/// with `stderr` populated becomes `is_error = true` per D-28.
pub fn from_exec_result(result: ExecResult) -> KernelToolResult {
    if result.success {
        KernelToolResult {
            is_error: false,
            content: vec![ToolContent::Text(result.stdout)],
            structured: None,
        }
    } else {
        let body = if !result.stderr.is_empty() {
            result.stderr
        } else {
            result.stdout
        };
        KernelToolResult {
            is_error: true,
            content: vec![ToolContent::Text(body)],
            structured: None,
        }
    }
}
