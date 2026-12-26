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

That deadline clamp applies to local foreground `shell` calls, where the local
watchdog enforces `timeout_ms`. On an execution-bound context, `KernelKj`
commands have no local watchdog; workspace programs are bounded by the remote
execution provider's own timeout.

## End a turn with `kj yield`

`kj yield` ends the model's turn. Send it as the only tool call of a reply,
as one foreground `shell` command with literal arguments. Add no pipe,
redirect, stdin, second command, or flag before `yield`. `--done`, `--blocked`,
`--gave-up`, and `--refused` also need `builtin.turn:done`; `--inert` does not.

The gate policy must allow the call. If uncovered commands require approval,
the operator can allow just this command in an applicable section of
`/config/kernel/gate.toml`:

```toml
[global]
allow = ["kj yield"]
```

A section with `uncovered = "allow"` also covers it. A `deny` entry for the key
wins over both in the same section. The shipped policy does not list the key,
and the key covers no other command.

A yield never waits for approval. If the policy or a hook would ask about it,
the call is rejected, no ask is opened, and the turn continues. Correct the
call, or continue the work and finish the turn as usual.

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

- `[data]` gives structured data as JSON. The tool omits it if stdout already
  shows the same JSON value or lists the array's strings, numbers, or booleans
  one per line in order. A cut stdout preview drops the structured copy.
- `[cwd now /work/sub]` gives the new working directory for subsequent calls.
- `[warning: …]` identifies a condition to correct before continuing.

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
