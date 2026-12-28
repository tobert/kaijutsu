# Input routing, vi editing, and file buffers

## Reading a turn and stopping it

The TUI separator shows the connected kernel, performer,
backend and model. An effort in parentheses comes from the context slot.
A provider may apply its own defaults. At narrow widths, work and review
indicators take priority. Check `kj context info` for the full slot.

The TUI shows `turn active` from turn events or a recent context
listing. A delayed listing cannot override a start or outcome received
while the listing was in flight.
The TUI can show a more specific phase from the stream or a running block.
An ask identifies a wait for review. A running tool does not tell us
whether the underlying job has finished.

In TUI conversation mode press `Ctrl+C` once to stop after the current
step. Press again to abort. A third press in the same sequence also clears
the draft. Keyboard interrupts check the kernel for active work first. An idle press leaves the draft alone.

Press `Ctrl+Z` to open the context's kaish REPL. A second press suspends
the TUI even if the kernel is still opening the REPL. Run `fg` in the host
shell to resume the TUI. Inside kaish, `fg` returns to the conversation.

## TUI prefix chords

The TUI reads `Ctrl+A` as a prefix and the next key as its chord
(`crates/kaijutsu-tui/src/keys.rs`). The chords keep the screen/tmux habit, and vi
surfaces keep the standard vi keys. These chords open full-screen surfaces.

| Action | Keyboard | Intent |
|---|---|---|
| Open the Roster and recent Boards dashboard; the same chord closes it | `Ctrl+A` then `"` | `TogglePicker` |
| Open the Neo Boards browser; the same chord closes it | `Ctrl+A` then `b` | `ToggleBoards` |
| Open Live Music / Stage; the same chord closes it | `Ctrl+A` then `m` | `ToggleStage` |
| Open the Context Diagnostics / RC trace log for the current context; the same chord closes it | `Ctrl+A` then `t` | `ToggleDiagnostics` |
| Open the ABC sheet music viewer for the nearest ABC score block at or above the reader's line | `Ctrl+A` then `s` | `OpenScore` |

`Ctrl+A s` does not toggle. With no ABC score block in reach, a note says why
and the screen stays as it was.

### Context Diagnostics and trace log

`BlockKind::Trace` blocks (successful RC lifecycle runs and other
operator-facing diagnostics) stay out of the conversation transcript, except a
typed diff authored as a `Trace` (`ContentType::Diff`, the workbench's live
diff), which stays inline so `Ctrl+A v` can open it; failed RC runs land as
`BlockKind::Error` and still show inline. `Ctrl+A t` opens the
current context's full-screen Diagnostics view: the health summary
(performer, model, cwd, placement, state, tokens, cache, costs and guardian
state) above every `Trace` and `Error` block in document order, unfolded.
`j`/`k` and the arrows scroll, `PageUp`/`PageDown` page, `g`/`G` jump to the
top or bottom, `/` filters the trace text, and `Esc`, `q`, or `Ctrl+A t`
closes it.

### Roster and Boards dashboard

`Tab` and `BackTab` move focus between the Roster and the 20 most recent
board topics. `/` filters both lists. `Enter` switches to a context (or a
track's score context), filters to a guardian's watched contexts, or opens a
topic in the Boards browser. `z` zooms the focused pane; `z` or `Esc`
restores the split. `Space` expands the selection preview; `v` hides or shows it.

The Roster shows explicit pins first (`0◆`–`9◆`), then fluid contexts,
guardians, and tracks. Fluid row order holds while the dashboard is open
and across reopens for five minutes. Digits still reflect the current
`Ctrl+A` shortcuts. `s` cycles sticky, activity, running, and name order;
`m` shows or hides quiet unpinned mirror sessions; `h` opens the horizon.
`p` pins to the lowest free slot, `P` prompts for a slot from `0` to `9`,
`d` demotes or unpins, and `Z` pauses or resumes. `a` archives and `c` concludes.

The [dashboard timeline proposal](dashboard.md) shows how to follow
an exchange from the Roster to a report, its tests and the discussion
that led to it. The timeline is not available in the TUI yet.

## The vi editor and registers

`vi` opens a real vi-like editor on a file or configuration block. The editor is a kernel-owned session driven through a tool-shaped surface; a client, a model, and headless tests all act as drivers of the same `EditorCore` engine (`kaijutsu-editor` crate).

- **Editor sessions and rollback:** Kernel sessions hold argument lists and manage `EditorCore` instances. Rollback and checkpoints use `Buffer.saved_content`. The entanglement guard (`peer_wrote`) ensures cleanup drops sessions without overwriting concurrent sibling writes.
- **Shared register store (`editor_registers`):** Text registers (unnamed, numbered, named `"a`–`"z`) are shared across sessions and client compose buffers via a kernel-owned register store.
- **Command dialect (`:`):** Core verbs (`:w`, `:q`, `:wq`, `:q!`, `:x`, `:w!`), argument lists (`:n`, `:N`, `:first`, `:last`, `:args`, `:wn`), substitute (`:s/old/new/`, `:%s/…/…/`), and search/dot-repeat (`/pat`, `.`) are fully supported. There is no `:r` or `:e`: the editor reads no files and runs no commands. Pull text in from the Ctrl-Z shell (the active context's kaish) and paste it.
- **Argument list recovery:** `:n`, `:N`, `:args`, `:first` and `:last` navigate multi-file sessions; `vi <file>` with a file already in the session's list joins it. Swap recovery (`vi -r` / `kj vi recover`) loads recovered edits into dirty buffers pending explicit acknowledgment (`kj swap ack` / `kj swap discard`).

## File buffers and swap recovery

**Disk is the source of truth.** File buffers are caches, never replacements for disk.
- **`dirty_file_buffers` swap table:** Unsaved work is persisted in durable file documents as swap files. On reopen, the kernel announces recovered swaps rather than serving them silently.
- **W12 changed-on-disk guard:** `:w` refuses to overwrite a file that was deleted, or whose text differs from what the buffer was loaded from or last wrote, unless overridden with `:w!`. A new timestamp on the same text is not a change.
- **Writes past the buffer:** `kj config reset` and `kj rc add`/`rm` write the file directly. An open buffer with nothing unsaved then takes the new text. A buffer with unsaved text keeps it, the command fails and says so, and `:w` refuses.
- **`kj swap` management:** Use `kj swap list`, `kj swap ack '<path>'`, and `kj swap discard '<path>'` to inspect and resolve recovered swaps explicitly.
