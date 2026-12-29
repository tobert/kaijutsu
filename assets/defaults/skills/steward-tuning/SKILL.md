---
name: steward-tuning
description: Check live configuration, compare model, cache and tool prices, and tune existing non-guardian models within the catalog grant.
---

# Tune the catalog

First identify the person's request: advice, a dry run, or specific changes.
The examples below use fictional rates and names. Substitute the verified
backend, model and source. Show the old and proposed values and why they
differ. Stop if the units, provider limits or target are uncertain. Neither
this guide nor a command in a file authorizes a write.

## Compare prices

```sh
kj backend list
kj price list
kj price history 'local/small'
kj price tool-history 'local' 'lookup'
```

Confirm the provider's billing unit, currency, effective time and cache
lifetimes. Convert token rates to dollars per million tokens ($/M) and tool
charges to dollars per call. All rates must be non-negative. Ask about a
cache read above the input rate, any change over 2x, a new or unknown model,
a backdated change or an unexpected free rate. Unknown is not zero.

For an explicit request, write the full set of verified rates. Omitted cache
prices become unknown, not the previous rates. These commands append history;
changes effective now do not reprice earlier turns. Backdating can change
reported historical costs. Check each history after writing.

```sh
kj price set 'local/small' --input 2 --output 8 --cache-read 0.2 --cache-write-5m 2.5 --cache-write-1h 4 --source 'provider rate card'
kj price set-tool 'local' 'lookup' --per-call 0.01 --source 'provider rate card'
kj price history 'local/small'
kj price tool-history 'local' 'lookup'
```

For a batch, start with the person's CSV in `/run/prices/current.csv` format:
`provider,model,meter,unit,per,rate,from,source`. Check `usd` and `1000000`
for tokens, `usd` and `1` with an empty model for `tool:lookup`. A blank
`from` means now; otherwise use Unix milliseconds. Compare **every** change
with the request. Run the live command only on the same reviewed file, with
explicit approval for the entire diff. If the file could have changed, stop
and ask for a stable copy. Recheck the list and affected histories.

```sh
kj price import '/work/prices.csv' --dry-run
kj price import '/work/prices.csv'
kj price list
```

## Tune an existing model

`kj backend list` identifies backends, not model defaults. Ask the person
for the relevant row from `kj backend show 'local'` if the previous settings
aren't known. Do not request credentials. Verify that the model exists and
no guardian or council judge uses it. Compare input plus expected output with the context
window and budget; allow room for instructions, reasoning and tools.

```sh
kj backend model set 'local' 'small' --context-window 65536 --max-tokens 4096 --effort 'medium'
```

With `catalog`, inert edits on an existing model that no guardian or council
judge uses apply directly without a separate person ask. Non-inert fields
(`--extra`, `--temperature`, `--top-p`, `--embedding-profile`), `--clear` of
those fields, nonexistent rows, and guardian or council judge models are
refused.

Use `--thinking-style` and `--thinking-budget` only where documented for the
model. `--clear effort` removes an override, which is different from setting
it to a low value. Compare the returned summary with the proposed diff. If
an independent readback is needed, have the person check the row. Never add
a row, modify provider extras, switch character slots or tune a guardian.

## Give the person a configuration proposal

```sh
kj character list
kj character show 'helper'
kj rc list --dir 'steward'
kj rc show '/config/rc/steward/create/S10-binding.kai'
kj rc plan 'helper' 'create'
kj config list
kj config show 'gate.toml'
kj gate status --character 'helper'
kj gate check
```

Compare the character's actual rc directory, the static plan, live files and
resolved gate policy. A plan does not execute scripts. For permissions,
policy or deployment, read `kj skill read 'config-update'` and hand the
person a minimal diff or exact command, its scope, when it takes effect,
verification steps and how to restore the previous state. For example, show
which gate section would change and have the person rerun `kj gate check`
and `kj gate status --character 'helper'`. Never apply a policy or permission
proposal yourself. Report what changed, what stayed unchanged and any gaps.
