# kaijutsu-types

Shared identity, kernel, and block types for Kaijutsu — the relational foundation.

This crate defines the **canonical type vocabulary** that all other kaijutsu crates
align to. It has no internal kaijutsu dependencies — a pure leaf crate.

## Entity-Relationship Model

```
Kernel (KernelId)                     ← 会場 the meeting place
    ├── founded by Principal          ← starts the meeting, not "owner"
    ├── hosts many Contexts           ← conversations within
    └── does NOT fork                 ← only contexts fork

Principal (PrincipalId)               ← anyone who acts
    ├── founds Kernel
    ├── joins Kernel                  ← participant, peer to founder
    ├── creates Context
    ├── authors Block (BlockId = ContextId + PrincipalId + seq)
    └── opens Session (SessionId)

Context (ContextId)                   ← a conversation, NOT a document
    ├── belongs to a Kernel
    ├── contains Blocks               ← the universal content atom
    ├── forks / threads               ← isolated or parallel work
    └── drifts to other Contexts      ← cross-context knowledge transfer
```

**Design note — kernels don't fork.** The kernel is 会場 (kaijou), the meeting
place where monsters gather. It's singular. The founder starts the meeting;
participants join as peers. Forking creates complexity without benefit at the
kernel level — contexts fork for isolated exploration, and drift handles
cross-context communication. One meeting, many conversations.

**Well-known sentinel:** `PrincipalId::system()` — deterministic UUIDv5 for
kernel-generated blocks (shell output, system messages).

## Key Types

| Type | Purpose |
|------|---------|
| `PrincipalId` | Who (user, model, system) |
| `KernelId` | Which kernel instance |
| `ContextId` | Which context |
| `SessionId` | Which connection session |
| `Kernel` | Kernel birth certificate (founder + label) |
| `Context` | Context metadata (lineage + creator + label) |
| `BlockId` | Unique block address (context + agent + seq) |
| `BlockHeader` | Lightweight Copy-able subset for DAG indexing |
| `BlockSnapshot` | Serializable block state |
| `Session` | Session birth certificate (who + where + when) |

## Block Model

### BlockKind + Role

`BlockKind` says *what* a block is (`src/block.rs` has the full list):

| BlockKind | Role | Purpose |
|-----------|------|---------|
| `Text` | User/Model | Content (user message, model response) |
| `Thinking` | Model | Model reasoning (collapsible) |
| `ToolCall` | User/Model | Request to execute something |
| `ToolResult` | Tool | Execution response |
| `Drift` | System | Cross-context transfer |
| `File` | Asset | File content tracked in a context |
| `Error`, `Notification`, `Resource`, `Task` | varies | Faults, pages, attached resources, task entries |

`Role` has 5 variants: `User`, `Model`, `System`, `Tool`, `Asset`.

### Companion Enums

Mechanism metadata lives in companion enums on BlockSnapshot:

- **`ToolKind`** on ToolCall/ToolResult — which execution engine:
  - `Shell` — kaish command execution (default)
  - `Mcp` — MCP tool invocation
  - `Builtin` — kernel builtins

- **`DriftKind`** on Drift — how content transferred:
  - `Push` / `Pull` / `Merge` / `Distill` / `Commit`

### BlockHeader

Lightweight Copy struct for DAG indexing and LWW conflict resolution:

| Field | Type | Purpose |
|-------|------|---------|
| `id` | `BlockId` | Identity |
| `parent_id` | `Option<BlockId>` | DAG edge |
| `role` | `Role` | Who |
| `kind` | `BlockKind` | What |
| `status` | `Status` | Lifecycle (Pending/Running/Done/Error) |
| `compacted` | `bool` | Superseded by compaction summary |
| `collapsed` | `bool` | UI collapse state (LWW mutable) |
| `created_at` | `u64` | Wall-clock Unix millis |
| `updated_at` | `u64` | Lamport timestamp for LWW resolution |
| `tool_kind` | `Option<ToolKind>` | Execution engine |
| `exit_code` | `Option<i32>` | Tool exit code |
| `is_error` | `bool` | Error flag |

### BlockSnapshot

Full serializable block state. Extends BlockHeader with non-Copy fields:

- `content: String` — primary text
- `tool_name`, `tool_input`, `tool_call_id` — tool metadata
- `output` — structured output data (OutputData) for rich formatting
- `source_context`, `source_model`, `drift_kind` — drift provenance
- `file_path` — logical path for File blocks
- `order_key` — fractional index for sibling ordering (set by BlockStore)

Named constructors: `text()`, `thinking()`, `tool_call()`, `tool_result()`,
`tool_result_with_output()`, `drift()`, `file()`. Also `BlockSnapshotBuilder`.

`is_shell()` convenience: `tool_kind == Some(Shell) && kind.is_tool()`.

## Usage

```rust
use kaijutsu_types::{BlockId, BlockSnapshot, Context, Kernel, PrincipalId, Role, ToolKind};

let founder = PrincipalId::new();
let kernel = Kernel::new(founder, Some("team-dev".into()));
let ctx = Context::new(Some("default".into()), None, founder);

// A shell command; the author is part of the block id.
let cmd = BlockSnapshot::tool_call(
    BlockId::new(ctx.id, founder, 1),
    None,
    ToolKind::Shell,
    "shell",
    serde_json::json!({"command": "ls -la"}),
    Role::User,
    None, // tool_use_id: only for calls a model issued
);
assert!(cmd.is_shell());
assert_eq!(cmd.author(), founder);
```
