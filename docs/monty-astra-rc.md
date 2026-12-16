# Monty for Astra: proposed rc and gate change

Proposal only. Nothing here is applied to live config. It enables the
experiment in `docs/monty-lab.md` for one character. Do it after the server
runs a `monty` build with `--monty-experiment` and a systemd `MemoryMax=`.

## Safe on servers without Monty

`kj binding allow "builtin.monty"` succeeds when nothing serves
`builtin.monty` (a default build, or a `monty` build started without the
flag). The grant is stored and inert. The test
`kj::binding::tests::rc_may_allow_builtin_monty_on_a_kernel_without_it`
holds this. So a `set -e` script cannot break context creation there.

The grant does need Astra to be unconverted, or her authority file to name
it. At this writing there is no `rc/astra/authority.toml` in the live
config, so her contexts are unconverted. If she is converted later, the
rc lifecycle can only repeat a grant the file lists. Then list
`builtin.monty` under `optional` in her `[native]` table and let a person
activate it per context with `kj binding allow builtin.monty <context>`.
Drop the rc script in that case.

## rc script

Add `/config/rc/astra/create/S14-monty.kai`. Her other `create` scripts
point at the senpai copies, so this is a new file with its own text.

```sh
# Experimental: lets this context run Python in the kernel process
# (docs/monty-lab.md). The grant is by name; `*` never gives it. It is inert
# on a server without `--monty-experiment`. A fork does not inherit it and
# a rotation runs this script again.
set -e
kj binding allow "builtin.monty"
```

Her shell grant (`facade:shell`) comes from `S10-binding.kai`. Without it
Monty is denied.

## Gate

The shipped `assets/defaults/gate.toml` has no key for `monty`. A statement
no key covers falls to `uncovered`, which ships as `ask`. So by default
each `monty` call is escalated to ask: a person, or a guardian bound to the
context.

To let Astra run it without asking, add to the shipped file:

```toml
[rc.astra]
allow = [
  # existing entries ...
  "monty",   # in-process Python, no host calls; the source arrives on stdin
]
```

`allow` covers the command, never arguments: a redirect, heredoc or
substituted argument drops the statement back to the gate. The Python
travels as the tool's `stdin` parameter, so the bare `monty` command
matches. The ledger still records each call with its stdin.
