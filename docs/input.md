# Input routing, vi editing, and file buffers

## Reading a turn and stopping it

The TUI separator shows the connected kernel, performer, backend, and model
(effort in parentheses comes from the context slot; check `kj context info`).
`turn active` comes from turn events or a recent context listing; stale
listings never override a newer start/outcome.

- **`Ctrl+C`:** Once stops after the current step; twice aborts; a third press
  in the same sequence clears the draft (idle press leaves the draft alone).
- **`Ctrl+Z`:** Opens the context's kaish REPL; a second press suspends the TUI
  (`fg` resumes).
- **`Ctrl+O`:** Toggles fold on the reader's block (`kaijutsu_present::reader::target`).

The transcript scrolls without leaving the draft. While inserting or replacing,
`PageUp` scrolls in place without moving the draft cursor; `Up` does too on the
draft's first logical line (a soft-wrapped row is not another line). If your
terminal sends wheel or trackpad scrolls as arrows, inside a multiline draft
they move the cursor first. `Down` on the last line and `PageDown` move back
toward the live tail; `Esc` returns live and leaves insert, and `Ctrl+A [` enters
copy mode at the same place. Normal-mode scrolling still uses copy mode, and
terminal selection is unchanged. Returning to a scrolled context after a context
switch keeps its reading position in copy mode.

## The prefix table

`Ctrl+A` is the prefix chord (`crates/kaijutsu-tui/src/keys.rs`):

| Chord | Action |
|---|---|
| `Ctrl+A 0`–`9` | Switch to pinned/fluid roster digit |
| `Ctrl+A Ctrl+A` | Toggle previous context |
| `Ctrl+A c` | Switch to your root console |
| `Ctrl+A "` or `Ctrl+A w` | Toggle Roster & recent Boards dashboard |
| `Ctrl+A b` | Toggle Neo Boards browser |
| `Ctrl+A l` | Toggle approval ledger |
| `Ctrl+A m` | Toggle Live Music / Stage |
| `Ctrl+A t` | Toggle Context Diagnostics / unfolded `Trace` & `Error` view |
| `Ctrl+A v` | Open inline diff (`ContentType::Diff`) |
| `Ctrl+A s` | Open ABC score viewer for reader's block (does not toggle) |
| `Ctrl+A [` | Enter copy mode |
| `Ctrl+A ]` | Paste register |
| `Ctrl+A a` | Toggle ask card / attention jump |
| `Ctrl+A n` / `p` | Step to next / previous context |
| `Ctrl+A '` / `A` / `r` | Prefill `kj context switch` / `rename` / `rotate` |
| `Ctrl+A q` | Close & demote current context |
| `Ctrl+A d` / `k` | Reserved |

### Context Diagnostics (`Ctrl+A t`)

Routine `BlockKind::Trace` blocks stay out of the conversation transcript
(except `ContentType::Diff` workbench diffs and `BlockKind::Error`).
`Ctrl+A t` shows context health above every `Trace`/`Error` block unfolded;
`j`/`k`, arrows, `PageUp`/`PageDown`, `g`/`G`, `/` filter, and `Esc`/`q`/`Ctrl+A t` closes.

### Roster and Boards dashboard (`Ctrl+A "`)

`Tab`/`BackTab` switches between Roster (pinned `0◆`–`9◆`, fluid, guardians,
tracks; sticky order for 5 min) and the 20 most recent board topics. `/`
filters both, `Enter` opens/switches, `z` zooms, `Space` expands preview,
`v` toggles preview, `s` cycles sort, `m` toggles quiet mirror sessions,
`h` opens horizon, `Z` pauses/resumes, and `a` archives the selected context.
In the main Roster pane, `c` switches directly to your root console, even
when a filter hides it. The console has its own row and keeps any numbered
shortcut. If your console is unavailable, `c` does not switch contexts.
Proposed timeline views are tracked in [issues.md](issues.md).

## Placement keys

Inside the Roster dashboard, `p` pins to the lowest free digit, `P` prompts
for slot `0`–`9`, and `d` demotes/unpins (stepping `promoted → active → recent → archived`).

## The vi editor and registers

`vi` opens a kernel-owned session driven by `EditorCore` (`kaijutsu-editor`):

- **Viewport & paths:** Relative paths resolve from the context's VFS cwd
  (`ViBuiltin`, `-r` untouched). Markdown files render with paint-only soft
  wrap, source-number gutter, and Markdown source styles (`source_layout.rs`,
  `source_style.rs`).
- **Command dialect (`:`):** `:w`, `:q`, `:wq`, `:q!`, `:x`, `:w!`, `:n`, `:N`,
  `:first`, `:last`, `:args`, `:wn`, `:s`/`%s`, `/pat`, `.`. No `:r` or `:e`:
  the editor runs no commands and reads no files (use `Ctrl+Z` shell).
- **Shared registers (`editor_registers`):** Unnamed, numbered, and `"a`–`"z`
  registers sync across editor sessions and client compose buffers.
- **Rollback:** Checkpoints use `Buffer.saved_content`; `peer_wrote` guards
  against clobbering concurrent sibling writes.

## File buffers and swap recovery

**Disk owns file content.** Unsaved edits persist in durable file buffers (with
dual-write into `buffers.db`; see [storage.md](storage.md)) and `dirty_file_buffers`
swap markers. `:w` refuses to overwrite a deleted or modified file unless `:w!`
is used. `kj config reset` and `kj rc add|rm` update clean open buffers and
refuse against dirty ones. Manage recovered swaps with `kj swap list`,
`kj swap ack '<path>'`, and `kj swap discard '<path>'` (`vi -r` / `kj vi recover`).
