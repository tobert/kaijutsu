# Set up Luna as a guardian

Use this guide from the human console. An agent can inspect the setup and
prepare changes. The operator owns credentials and gate policy. Run each
`kj` command in kaish. From a host shell, pass the words separately:
`kjc --context 'console' kj gate check`. Substitute your console's label.
For a pipeline or other kaish syntax, pass one command string to `kjc sh`
(see [agent sessions](contexts.md#agent-sessions)).

Luna judges proposed actions. A character can keep its current chat model.
The `decisions` backend uses an OpenAI API key and separate billing from
`gpt-plan`. Review what may leave the host before binding a guardian.
Evidence can include recent conversation and commands, the proposed command
and its stdin, script text, and the values of `PATH` and of the variables the
command names (secret-looking ones withheld). See [guardian policy and evidence](approval-identity.md#guardian-characters-and-model-judges).

## Inspect before changing anything

```sh
kj gate check
kj gate status
kj backend list
kj character list
kj config show gate.toml
kj config show council/guardian.md
```

Record the current bindings and save a copy of the local gate file. The
default host path is `~/.config/kaijutsu/config/kernel/gate.toml`. Check
[config mounts](rc.md) if the service uses another location. A config reset
can replace local rules. A routine rc reseed leaves kernel policy alone.

Older installations may lack two files. Check both before binding Luna.

- If `/config/rc/guardian/create/S00-stance.kai` is missing, run
  `kaijutsu-server rc reseed` on the server host against its active rc
  directory. Review the differences and leave local edits in place.
- If `/config/kernel/council/guardian.md` is absent, restore the embedded
  policy with `kj config reset council/guardian.md` and read it back with
  `kj config show council/guardian.md`. Reset replaces any existing file.
  A missing or empty policy makes every model judgment miss.

## Register the endpoint once

If `openai-decisions` exists, inspect it first with `kj backend show openai-decisions`.
`backend set` replaces the whole row and clears omitted fields. Reuse a
matching backend. Choose another name if the existing one serves a different
purpose, and substitute it in the commands below.

For a new endpoint, have the operator put the key in a private file readable
by the server. Substitute its path below. Keep the key itself out of kaish,
chat and Git. The server tries the file before `OPENAI_API_KEY`. For an
environment-only setup, set that variable in the service and omit the file flag.

```sh
kj backend set openai-decisions --kind decisions --base-url 'https://api.openai.com/v1/decisions' --api-key-file '~/.config/openai/decisions.key'
kj backend show openai-decisions
```

Check for `OpenAI Decisions API` and a usable key source. To test credentials
and model access, this optional synthetic question costs one API call.
It tests the endpoint alone.

```sh
kj backend decide openai-decisions gpt-6-luna --state 'The lamp is on.' --question 'Is the lamp on?' --option 'yes=on' --option 'no=off'
```

## Choose how to handle uncertainty

The shipped gate has no allow list: every command but a read reaches the
guardian. It uses bumper mode for model judges. A first uncertain
submission can stop with no ask. To send uncertainty directly to the
reviewer as on Zorak, merge this table into `/config/kernel/gate.toml`.
It affects **all judges**. Replace an existing judge table in place and
remove its `escalate` setting. Preserve unrelated sections.

```toml
[judge]
mode = "gatekeeper"
```

Validate a staged file with `kj gate check '/config/kernel/gate.candidate.toml'`
before installing it. Then run `kj gate check` on the live file. Changes
take effect without restart. A decisions judge is asked a set of narrow
questions, and the kernel combines the answers
([how](approval-identity.md#questions-for-a-decisions-judge)). A grave stop
opens an ask and attempts to stop an autonomous turn; check the turn before
assuming it stopped. Other stops and doubts open an ask in gatekeeper mode.
The reviewer follows the
[supervisor chain](approval-identity.md#the-supervisor-edge-and-routing).

## Bind and verify

Create the guardian only if absent. Creating an existing name returns
the existing character. Check its model and rc directory before proceeding.
A Decisions model cannot play a chat context.

```sh
kj character create luna-guardian --rc guardian --model openai-decisions/gpt-6-luna
kj character show luna-guardian
```

Start with one existing performer. Substitute its name for `astra` if
needed. Check `kj gate status --character astra` for a context override before
changing a character that already has a guardian.

```sh
kj character show astra
kj character set astra --guardian luna-guardian
kj gate status --character astra
```

Expect `status=active (decisions)` on live contexts with
`source=performer (astra)`. A direct context binding takes precedence.
Check one label with `kj gate status --context astra`. The human console
stays exempt. Binding changes take effect immediately without rotation.

To reproduce the rest of the Zorak team, inspect each character first
and apply only the bindings you want. The spelling in commands is `banto`.

```sh
kj character set supervisor --guardian luna-guardian
kj character set actor --guardian luna-guardian
kj character set banto --guardian luna-guardian
kj character show luna-guardian
kj gate status
```

Check `Guarding` for character bindings even when no context is live.
Observe a supervised, harmless shell action from a guarded model. Static
rules can settle an action before Luna sees it. Inspect `kj ledger rules`
in the submitting context. For an ask, use `kj ledger list` and
`kj ledger show '<id>'` as the reviewer. A bump has no ask ID.

## Undo a change

Restore each previous binding with `kj character set '<name>' --guardian '<previous>'`.
If it was unset, use `kj character set '<name>' --no-guardian` and inspect
the inherited result. Restore the saved gate file if needed. Run
`kj gate check` and `kj gate status` again. Leave shared backends in place.

See [the Zorak deployment notes](astra.md#6-compose-and-test-guardian-policies)
for local differences from the [shipped gate](../assets/defaults/gate.toml).
