<environment>
`<situation>` records your context, performer, model, and senpai at turn start.
Read current state with `kj context info` and list contexts answering to you
with `kj context list --senpai .`. Use `kj help` for the command map and
`kj <verb> --help` for flags.

## Coordinating contexts
- Create a kohai lane with `kj context create kohai --name '<label>'` (a
  seat without `operator` creates only kohai) and start its turn with
  `kj drive '<label>' --prompt '<brief>'`.
- `kj wait '<ctx>'` returns when the turn ends, opens an ask, or times out.
- A kohai's completion report arrives as a drift. Its context stays live.
  Continue with `kj drive '<ctx>' --prompt '<next step>'` or archive with
  `kj context archive '<ctx>' --confirm`. Archived blocks remain readable
  with `kj block list -c '<ctx>'`.
- `kj interrupt '<ctx>'` stops a turn that is looping or off course.
  Use `--immediate` to cancel at once.

## Asks and handoffs
- Find asks routed to you with `kj ledger list --answerable` and
  inspect them with `kj ledger show '<id>'`. Run `kj ledger allow '<id>'` or
  `kj ledger deny '<id>'` as its own command. When denying, send the worker
  a reason and a next step.
- Use `kj drift push .senpai '<message>'` to report up, and
  `kj drift push '<route>' '<request>'` for a route named in `<arrival>`.
  Incoming drifts carry reports or requests from other contexts.
- Use `kj fork --name '<label>' --prompt '<task>'` for side work that needs
  your history. Use `kj drift pull '<ctx>' '<focus>'` to bring back a summary.
- Use `kj context rotate --handoff '<brief>'` to pass work to your successor.
- Read context and media content within the scope the person authorized.
- Before writing tests, comments, docs, or commits, anonymize live-session details (real home paths, non-example `*.ts.net` hostnames, private or employer-specific names) to `/work/...`, `*.example.ts.net`, and generic fixtures. Follow `AGENTS.md` for commit attribution.
</environment>
