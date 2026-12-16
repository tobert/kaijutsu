# Monty lab: disposable in-process Python

This experiment may change, disappear, or move out of process. Use only
small, trusted examples. A fault can terminate the **entire lab kernel**.
Do not use the allocator in a running server. The ordinary kernel neither
arms it nor registers the tool, even when Cargo unifies features. The
server path below runs the same guest without the allocator, and without a
memory bound.

## Try the two entry points

Use Rust 1.98 or newer for Pydantic Monty 1.7.0. From the workspace root:

```sh
cargo build --locked -p kaijutsu-kernel --features monty-experiment,test-util --bin monty-lab
printf '%s\n' '{"python":"[x*x for x in range(5)]"}' | timeout 15 target/debug/monty-lab --arm --grant-shell --grant-monty
printf '%s\n' '{"python":"sum(range(5))"}' | timeout 15 target/debug/monty-lab --arm --grant-shell --grant-monty --shell
```

The first call goes through the broker's `monty(python)` adapter. The second
calls `shell` directly. Both use the literal kaish command `monty` and pass
Python separately on stdin. Look for `[0,1,4,9,16]` and `10` in the shell
envelopes' `data` fields. Check `status`, `stderr` and `error` for failures.
Use `--arm --schema` to inspect the input schema. Each invocation accepts
up to 16 JSON lines, each at most 16 KiB including the newline.

`--arm` creates a temporary kernel with its own database and an in-memory
gate. The grants apply only to the lab context. Both paths require the
writable shell and `builtin.monty`; `*` does not grant Monty. Neither grants
host execution. No character, rc defaults or live permissions change. A
future character-authority integration would need an explicit grant too.

The lab gate allows the fixed command by default. Add `--review` to ask
instead: the lab shows the pending ledger entry's command, exact stdin and
description without running it. **Do not put secrets in the source.**
The model judge's planned command is not the separate stdin payload. The
lab has no model judge, approval worker or provider connection.

## Limits and cancellation

Each request gets a fresh interpreter with no host callbacks or mounts.
Only a final expression returns data; `print` is discarded. Input is 1–4096
UTF-8 bytes. Return booleans, signed 64-bit integers, finite floats, strings,
lists, tuples (as arrays) or string-keyed dictionaries. The result is limited
to 4096 JSON bytes, 128 values and six levels below the root. No `kj` calls.

Both calls use the foreground shell runtime task, not a task-board entry.
Background shell calls normally link a durable operation to a context-local
kaish job. The lab does not expose background mode. `--cancel-first` probes
caller cancellation when the first worker starts. Cancellation stops the
wait, not a running interpreter. One worker holds admission until it exits.

The shell timeout is 2 seconds. The interpreter checks a 100 ms execution
budget and recursion depth 32. Compilation and result conversion are outside
the execution budget. The 8 MiB soft memory check and 128 MiB hard ceiling
count allocator activity across the process relative to a baseline, not
per-guest RSS or stack space. Other kernel work can affect these checks.
The hard ceiling can abort the process. Keep an external timeout.

```sh
cargo test --locked -p kaijutsu-kernel --features monty-experiment,test-util --test monty_lab -- --test-threads=1
```

## Server path (experimental, no memory bound)

One character can run Monty inside the live kernel process. This can crash
the kernel. Subprocess isolation is later work.

Two switches, both off by default:

```sh
cargo build --locked -p kaijutsu-server --features monty
kaijutsu-server --monty-experiment
```

The default server build does not compile Monty. A `monty` build that starts
without the flag behaves exactly like a default build. The flag on a build
without the feature refuses to start.

With both on, the kernel registers the `builtin.monty` instance and the
`monty` kaish builtin in model-facing writable shells. Neither runs for a
context until that context holds a `builtin.monty` grant by name and the
writable shell. Both are checked on every call against the effective binding
the broker reads at that moment, so a revocation applies at once. The
`monty` shell command checks the context its shell was made for, which
`kj context switch` inside that shell does not change. `*` never grants it.
A fork's child does not inherit the grant, in any build. Rotation starts a
fresh context, so the character's `create` rc grants it again. The gate sees
the literal command `monty` with the Python on stdin. See
`docs/monty-astra-rc.md` for the grant and the gate rule.

### Memory is not bounded

The server does not install `monty_alloc`. Monty's `max_memory` needs it and
is otherwise silently ignored, so the server path sets none. Do not read a
memory limit into the code.

Still enforced: the 100 ms execution budget, recursion depth 32, input of
1 to 4096 bytes, and a result of 4096 JSON bytes, 128 values and six levels.
One interpreter runs at a time per process; a second call while one runs is
refused ("Monty is busy"), not queued.

Not enforced: memory. The time budget cannot interrupt one large native
allocation. On a host that overcommits memory (`vm.overcommit_memory` 1, or
the default heuristic for a size it accepts), a source such as `[0]*10**10`
or `'a'*10**11` gets its allocation, then faults pages in until the host
runs short: swap fills, the machine slows, and the kernel's OOM killer ends
a process, most likely this kernel. Where the allocation is refused, the
kernel process aborts at once. Either way in-flight work is lost.

An interpreter that never returns keeps the one-interpreter permit until
the process ends, so every later `monty` call is refused, and it can keep
the kernel from shutting down cleanly: the worker that runs it waits for it.

Before activating this on a service, set `MemoryMax=` (and a small
`MemorySwapMax=`) in its systemd unit so the kernel's cgroup, not the host,
takes the failure. This repo does not change the unit.
