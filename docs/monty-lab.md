# Monty lab: disposable in-process Python

This experiment may change, disappear, or move out of process. Use only
small, trusted examples. A fault can terminate the **entire lab kernel**.
Do not use the allocator in a running server. The ordinary kernel neither
arms it nor registers the tool, even when Cargo unifies features.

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
