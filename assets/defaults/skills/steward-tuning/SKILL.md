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

## Inventory before proposing a change

```sh
kj catalog audit --json
kj models
kj price list
```

Compare configured backend models and aliases, character models and slots,
protected guardian and council judge bindings, and price coverage. The audit
shows local configuration, not the provider's remote inventory. Flag unpriced
or unpinned references; unpinned does not mean retired. Confirm lifecycle with
the provider. Audit token rates are integer micro-USD per million tokens;
`null` is unknown, not zero. Do not add a model row to fix an inventory gap.
If the full report is large, use `kj catalog audit --model '<backend/model>' --json`
to filter to one exact backend/model.

## Compare prices

Read `kj skill read 'provider-pricing'` to verify official rates, model IDs,
units, and billing scope before preparing a diff. Use exact backend/model IDs
and inspect the affected histories:

```sh
kj price history 'local/small'
kj price tool-history 'local' 'lookup'
```

Ask about a cache read above the input rate, any change over 2x, a new or
unknown model, a backdated change or an unexpected free rate.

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

For a batch, use the `/run/prices/current.csv` header:
`provider,model,meter,unit,per,rate,from,source`. Use `usd` and `1000000`
for tokens; `usd` and `1` with an empty model for `tool:lookup`. A blank
`from` means now; otherwise use Unix milliseconds.

To preview pasted rows without a file, run `kj price import - --dry-run`
with the CSV (including its header) in the local shell tool's separate `stdin`
string. Prefer `shell_readonly` when it is bound and available. Paste only
public price rows, never credentials, private invoices, or customer data.
The writable shell may record `stdin` in approval history even for automatic
decisions. The 64 KiB limit applies to the preview parser, not to what approval
history can retain. The preview writes no prices.

Stdin is preview-only. For a live import, have the person provide a stable file
and preview it as shown below. Compare **every** change with the request.
Apply only the same reviewed file with explicit approval for
the entire diff. If the file or baseline rates may have changed, preview again
and obtain approval for the new diff. Recheck the list and affected histories.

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

With `catalog`, submit only inert edits on an existing model that no guardian
or council judge uses. Non-inert fields (`--extra`, `--temperature`, `--top-p`,
`--embedding-profile`), `--clear` of those fields, nonexistent rows, and
protected models are refused. Respect any ask opened by the gate.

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
