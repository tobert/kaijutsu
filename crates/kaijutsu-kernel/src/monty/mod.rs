//! Experimental in-process Python guest (Pydantic Monty). Opt-in at build
//! (`monty-experiment`) and at run time (`Kernel::enable_monty_experiment`).
//! See `docs/monty-lab.md`. A fault here can end the whole kernel process.
pub mod guest;
mod adapter;

pub use adapter::{Adapter, Input, shell_request};
pub use guest::{MAX_BYTES, STARTED, make, memory_is_bounded};

/// The broker instance that carries the typed `monty(python)` tool. `*` never
/// grants it; a context needs this name in its binding, plus the shell.
pub const INSTANCE: &str = "builtin.monty";
