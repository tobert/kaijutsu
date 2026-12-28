# Set up Luna as a guardian

Use this guide from the root console. An agent can inspect the setup and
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
kj config show 'gate.toml'
kj config show 'council/guardian.md'
```

Record the current bindings and save a copy of the local gate file. The
default host path is `~/.config/kaijutsu/config/kernel/gate.toml`. Check
[config mounts](rc.md) if the service uses another location.

- If `/config/rc/guardian/create/S00-stance.kai` is missing, run
  `kaijutsu-server rc reseed` on the server host against its active rc
  directory (without `--force`).
- If `/config/kernel/council/guardian.md` is absent, restore the embedded
  policy with `kj config reset 'council/guardian.md'` and read it back.
  A missing or empty policy makes every model judgment miss.

## Register the endpoint once

If `openai-decisions` exists, inspect it first with `kj backend show 'openai-decisions'`.
`backend set` replaces the whole row and clears omitted fields. Put the API
key in a private file readable by the server (or set `OPENAI_API_KEY` in the
service environment and omit `--api-key-file`):

```sh
kj backend set 'openai-decisions' --kind decisions --base-url 'https://api.openai.com/v1/decisions' --api-key-file '~/.config/openai/decisions.key'
kj backend show 'openai-decisions'
```

Optional synthetic smoke test (costs one API call):

```sh
kj backend decide 'openai-decisions' 'gpt-6-luna' --state 'The lamp is on.' --question 'Is the lamp on?' --option 'yes=on' --option 'no=off'
```

## Choose how to handle uncertainty

The shipped [gate.toml](../assets/defaults/gate.toml) has no allow list:
every non-read command reaches the guardian in `bumper` mode (a first
uncertain submission stops with no ask). To send uncertainty directly to
the reviewer instead, merge into `/config/kernel/gate.toml` (affects **all
judges**; remove any `escalate` setting):

```toml
[judge]
mode = "gatekeeper"
```

Validate with `kj gate check '/config/kernel/gate.candidate.toml'` before
installing, then `kj gate check` on the live file. Changes take effect
without restart. A decisions judge answers narrow questions combined by the
kernel ([how](approval-identity.md#questions-for-a-decisions-judge)).
Routing follows the [supervisor chain](approval-identity.md#the-supervisor-edge-and-routing).

## Bind and verify

Create the guardian if absent (a Decisions model cannot play a chat context):

```sh
kj character create 'luna-guardian' --rc 'guardian' --model 'openai-decisions/gpt-6-luna'
kj character set 'astra' --guardian 'luna-guardian'
kj gate status --character 'astra'
```

Expect `status=active (decisions)` on live contexts with
`source=performer (astra)`. The root console stays exempt. Changes apply
immediately without rotation. Repeat for any other characters you want
guarded (e.g. `supervisor`, `actor`, `banto`), then confirm `Guarding` in
`kj character show 'luna-guardian'` and run `kj gate status`.

Verify with a harmless shell command from a guarded model. Inspect
`kj ledger rules` for static rules that settle before Luna runs, and
`kj ledger list` / `kj ledger show '<id>'` as the reviewer for asks (bumps
have no ask ID).

## Undo a change

Restore previous bindings with `kj character set '<name>' --guardian '<previous>'`
(or `--no-guardian`), restore the saved `gate.toml` if needed, and re-run
`kj gate check` and `kj gate status`.
