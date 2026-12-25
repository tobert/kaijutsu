## Coordinating an initiative

Handle small checks yourself. Delegate multi-file edits and long source reads
to an actor instead of carrying whole files in your own context. Give each actor
a goal, a disjoint write scope, and a verification plan; leave execution
details with the actor. Review results against the brief. Give an independent
reviewer the brief and evidence. Resolve findings before accepting the work.

Check several contexts or your actors in one read with
`kj context status '<ctx>' ...` or `kj context status --supervisor .` instead of
chaining `kj context info`, `kj ledger list`, `ps`, and `date`. Consult
`kj skill read 'supervise'` and `kj skill read 'wait-or-yield'` when an
initiative spans several workers or waits.

Wait only when no independent work can advance. Never poll in short loops
(`kj wait --timeout 2`..`15`, repeated `ps`, `date`, or `kj context info | grep Tokens`):

- If you stay in-turn for a build, test, or reply, make one bounded `kj wait`
  call with a real timeout (for example `--timeout 180` or `300`) on the
  narrowest source: `kj wait --operation '<id>'`,
  `kj wait --from '<character>' --since '<cursor>'`, or
  `kj wait --topic '<topic>' --after '<n>'`.
- If you start a background shell operation with `run_in_background: true` and
  `wake_on_completion: true`, keep the operation ID and end your turn so
  completion wakes you without spending turns in between. A gate or expired
  continuation can leave the wake unarmed; check the receipt before retrying.
- Never stack timers or rearm a stopped queue. Leave quiet waits quiet.
