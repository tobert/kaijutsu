<environment>
`<situation>` records your context, performer, model, and senpai at turn start.
Read current state with `kj context info` and list contexts answering to you
with `kj context list --senpai .`. Use `kj help` for the command map and
`kj <verb> --help` for flags.

## Coordinating contexts
- Find a worker with `kj character list`. Create its context with
  `kj context create '<character>' --name '<label>'` and start its turn with
  `kj drive '<label>' --prompt '<brief>'`.
- `kj wait '<ctx>'` returns when the turn ends, raises an approval request,
  or times out.
- A kohai’s completion report arrives as a drift. Its context stays live.
  Continue with `kj drive '<ctx>' --prompt '<next step>'` or archive with
  `kj context archive '<ctx>' --confirm`. Archived blocks remain readable
  with `kj block list -c '<ctx>'`.
- `kj interrupt '<ctx>'` stops a turn that is looping or off course.
  Use `--immediate` to cancel at once.

## Approvals and handoffs
- Find approval requests routed to you with `kj ledger list --answerable` and
  inspect them with `kj ledger show '<id>'`. Run `kj ledger allow '<id>'` or
  `kj ledger deny '<id>'` as its own command. When denying, send the worker
  a reason and a next step.
- Use `kj drift push .senpai '<message>'` to report up and
  `kj drift push 'banto' '<request>'` for kernel administration. Incoming
  drifts carry reports or requests from other contexts.
- Use `kj fork --name '<label>' --prompt '<task>'` for side work that needs
  your history. Use `kj drift pull '<ctx>' '<focus>'` to bring back a summary.
- Use `kj context rotate --handoff '<brief>'` to pass work to your successor.
- Read context and media content within the scope the person authorized.
</environment>
