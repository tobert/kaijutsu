# Read a shell result

The `shell` tool returns text to the model. Stdout comes first. If there is
stderr, it follows a `[stderr]` line, even when stdout is empty. A refusal
reason also appears there. Check the status after the output: stderr alone
does not mean the command failed.

A simple success shows only its output. If there is no output and no other
information, you see `[no output]`.

## Decide whether to retry

| Status after the output | What to do |
|---|---|
| `[exit N]` or `[failed; no exit code]` | The command failed. Check for partial changes before retrying. |
| `[rejected: the program did not run]` | Correct the reported problem before submitting again. |
| `[waiting for approval; not run yet: …]` | Report the ask ID. Do not submit a duplicate. |
| `[running in the background: …]` | Keep the operation ID and wait for the result. |
| `[timed out waiting; the command may still be running: …]` or `[the outcome never arrived: …]` | Check the operation or verify its effects before retrying. |
| `[operation ID]` | The operation completed successfully. Keep the ID for reference. |

The `…` stands for an operation ID, an ask ID, or both, when available.
Use `kj wait --operation '<id>'` for the result. Add `--timeout <secs>` for a
short peek, or `--timeout 0` to poll once: a wait that reaches its timeout
reports the operation's status (`running`) and exits 0, not an error.
`kj wait --ask '<id>'` reports the approval decision, not the command outcome.

For a long build, use `kj wait --operation '<id>' --brief` to check the
outcome without bringing the command, logs, nested data or notifications
back into the conversation. In JSON, `status: done` means the wait has
settled. Check `state.envelope.status` and `state.envelope.exit_code` for
the command. A missing exit code does not mean success. The last ask ID
in `state.receipt.ask_id` need not still be pending. Omit `--brief` to see
the end of the logs. For warnings, errors or a retention problem, inspect
the full receipt with `kj wait --operation '<id>' --json`. Neither read
consumes the result or repeats the command.

That deadline clamp applies to local foreground `shell` calls, where the local
watchdog enforces `timeout_ms`. On an execution-bound context, `KernelKj`
commands have no local watchdog; workspace programs are bounded by the remote
execution provider's own timeout.

## End a turn with `kj yield`

**Wait** to get a result in this turn. **Yield** to end this turn.
Neither cancels a job. A timeout returns to the caller. A successful
`kj yield` takes effect in the turn loop without another model reply.
Only the model's own turn can use it. To stop a running turn from
outside it, use `kj interrupt`.

If you own the work but need someone to call you back explicitly:

```sh
kj yield --inert --reason 'Waiting for the owner to pick a target'
```

This schedules no wake and sends no completion report. To report an
outcome to the supervisor, use the `done` tool or its shell form:

```sh
kj yield --done --feedback 'Reproduced the bug. Both controls passed.'
```

`--done`, `--blocked`, `--gave-up` and `--refused` take `--feedback`
and require `builtin.turn:done`. They use the same reporting route as
`done`. `--inert` takes `--reason` and doesn't require that tool.

A supervisor report doesn't close a tracked assignment. If you owe a
result to `.reply-to`, send it before ending the turn. The sender and
the supervisor may be different. See `kj drift push --help`.

Both inert and reporting yields end automatic resumes for the current
continuation chain, including earlier turns' work. If you're relying
on a background completion to wake you, **don't yield**. End the turn
normally where allowed. Keep the operation ID either way.

Send `kj yield` as the only tool call of a reply, as one foreground
`shell` command with literal arguments. Add no pipe, redirect, stdin,
second command or flag before `yield`. Run `kj yield --help` alone
for the available modes.

Inert and reporting yields need no gate key. A `deny` or `ask` entry
for `kj yield` in `/config/kernel/gate.toml` still refuses any yield.

A yield never waits for approval. If the policy would ask about it,
the call is rejected, no ask is opened, and the turn continues. Correct the
call, or continue the work and finish the turn as usual.

### End the turn and wake once on a tracked reply

In a kernel-driven model actor, take a read-only baseline with
`kj wait --on '@replies' --timeout 0` before sending a tracked assignment.
Use `--reply-to .` on the assignment. If you still need a result, use the
baseline cursor in a separate foreground shell call:

```sh
kj yield --wake-on '@replies' --since '<cursor>' --expires 5m
```

The yield needs effective `drive` authority and a gate that allows
`kj drive --if-idle` without asking. It does not extend the current
continuation window. The receipt gives the effective expiry in Unix
milliseconds, clipped to that window. Only a delivered tracked assignment
reply addressed to this actor generation can match. Ordinary drifts and
worker status changes do not match. Remote execution shells do not support
arming a reply wake.

The shell returns a proposed wake ID. Registration commits at turn
settlement; if it fails, the turn continues with the reason. `kj context
wake-status '<id>'` shows whether a wake is armed, coalesced, expired,
declined, canceled, admitted or started. `kj context wake-cancel '<id>'`
cancels a still-armed wake without changing its replies or jobs. The
performer and a verified lineage owner can use both commands.

If the running turn already received every matching reply, no extra turn
is needed. Otherwise, the kernel admits at most one idle continuation
using the first unseen matching reply as its anchor. A second wake request
in the same continuation leaves an unexpired arm intact and returns its ID.
Cancel that wake before arming another.

An armed wake survives restart within its original deadline; it does not
follow rotation. If the kernel stops after admitting
but before starting the wake, the receipt keeps the admission and does not
retry it. The reply is still available with `kj wait --on '@replies'` and
its original cursor while that cursor remains valid, or in the context log.

## When a hook asks about a command

The kernel checks a `shell` or `shell_readonly` call before a hook opens an
ask. If the arguments are invalid or the command does not parse, the call is
refused, no ask is opened, and nothing runs. Correct the command and call
again.

An approved command runs once, in the shell the ask names. Only an ask that
names the kernel's own shell, by instance and tool, runs there. An approved
call to another server's tool, even one named `shell`, waits for the caller to
make the same call again. If a stored ask holds a command but does not name
one of the kernel's own shells, approving it runs nothing and spends the
approval.

## Request a wake for background work

`wake_on_completion: true` requires `run_in_background: true`. The notice
identifies the operation and its status. Read the receipt with
`kj wait --operation '<id>'` for output or the reason for a refusal. A wake
request does not extend the continuation window or guarantee another turn.
If a hook requires approval and the caller cannot publish a receipt to keep
this setting, the kernel refuses the call without opening an ask. A context
bound to a remote workspace accepts only `command`.

## Read the remaining lines

- `[cwd now /work/sub]` gives the new working directory for subsequent calls.
- `[warning: …]` identifies a condition to correct before continuing.

### A cwd of '/'

When a context's working directory is `/` (or is reset to `/` after a deleted
directory), relative paths resolve against the VFS root mount table rather than
a writable workspace; `cd` into a project directory before running relative
edits or builds.

## Ask for structured data

The result shows a command's text. To read its structured data, such as full
IDs or fields the text leaves out, run it with `--json`, which prints the data
as stdout: `kj context info --json | jq '.usage'`. A loop needs no flag:
`for id in $(kj context list); do …; done` walks the structured values. The
MCP `shell` tool shows a model the same text.

## Recover cut output

Check the limit in your `shell` tool description. The default is 40 KiB per
stream. For text, the preview keeps up to 12 KiB from the start and 24 KiB
from the end at that limit. It cuts at line breaks when possible.

- `[cut: lines A-B, …]`: use the printed `sed -n` command to read the missing
  lines from `/v/cas`. Line numbers start at 1. Request smaller ranges if the
  result is still too large.
- `[cut: bytes …]`: the cut crosses a line. Use the path in the trailing
  `[output truncated: …]` or `[stderr truncated: …]` notice. Large binary
  output gets a notice instead of a text preview.
- Check what the notice says was saved. Past the shell's 4 MiB capture
  ceiling, only the retained bytes are available. If storage failed, there
  is no copy.
- `[cut: N bytes, over the B-byte result limit]` means the broker cut the
  combined result without saving a copy. Its default shell budget is 64 KiB.
  If no copy is available, narrow the original query when safe to repeat.
