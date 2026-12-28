# Approval identity and gate policy

Every context that does work answers to one other context: its **supervisor**. The supervisor character reviews the work. The character performing an operation cannot approve it, from any context, except self-confirmation at a root console.

## The supervisor edge and routing

`contexts.senpai_ctx` names the supervisor context. It is null only for a root console. Asks climb `senpai_ctx` to the first live character reviewer:
1. Let S be K's `senpai_ctx`. If S is null (root console): when actor A is K's live root character, it is a self-confirmation; when A is not root and K's performer is live root, that root reviews it; otherwise resolution refuses.
2. A supervisor with no performer is passed over.
3. The reviewer is S's character when live, not A, and not K's performer.
4. When S's character is A or K's performer, climb: K becomes S and repeat.

**Self-confirmation:** At a root console the actor is the context's own character. The ask is recorded as a self-confirmation. A model turn refuses when its performer would review itself.

**Escalation and Authority:** The performer of a context's supervisor or its lineage root may move it, escalate its asks, rotate it, or archive it.

## Three identities

| Field | Meaning |
|---|---|
| `principal_id` | Authenticated requester; retained for capability and redemption scope |
| `actor_id` | Character performing this invocation |
| `reviewer_id` | Effective reviewer snapshotted on the ask |

## Gate policy layers (gate.toml)

`gate_policy::evaluate(planned_statements, ctx)` returns per-statement verdicts: Allow, Deny, or Uncovered.

### Layers, bottom to top
1. **Builtin**: `kj` calls that only read, `kj ledger`, `--help`, a drift along the supervisor edge, a literal `kj yield`, the archive of a direct actor, and the MCP bridge's own `kj session attach` when it is all the submission does. A [reply wake](shell-envelope.md#end-the-turn-and-wake-once-on-a-tracked-reply) additionally needs self-drive authority and a policy allow without asking. The bridge's `kj context archive` of the context that mirrors its own session, or one of that session's subagents, is one too.
2. **Global config**: `/config/kernel/gate.toml`, `[global]`.
3. **Performer config**: `[rc.<dir>]`, `[root]`, `[character.<name>]`. Narrowest decides.
4. **User explicit**: Learned rules (`approval_rules` and `approval_rule_families`) via `kj ledger allow --remember`.

Top wins. A learned person allow overrides config deny. Structural conditions (redirects, background flags, heredocs) drop family-keyed allows to Uncovered, whereas exact digest-keyed rules override them. Verbs decided by their target check literal arguments against the database (e.g., `kj drift push`, `kj context archive`, `kj context demote`, `kj character set --no-root`, and character retirement).

The shipped file has no `allow`, `ask` or `deny` key, so whatever the built-in
rules and learned rules do not decide goes to the judge, which reads what the
command will do. The keys keep
working for an operator who writes them. A file an earlier kernel seeded keeps
its keys until it is reset (`kj config reset gate.toml`). `kj gate check` names the keys that equal an earlier default.

**A kernel with no guardian asks a person about every shell command that the
built-in rules, a learned rule or an operator's key does not decide**, which is
everything but reads. The kernel warns at start.

## Changes to kaijutsu itself

An agent does not change kaijutsu itself; a person does. This is the one fixed
rule in the gate. The kernel applies it to the final argv of a `kj` verb, after
the shell has expanded it and piped content is in it, so it does not depend on
how the command was spelled or which gate keys exist.

The verbs, listed in [`kj/person.rs`](../crates/kaijutsu-kernel/src/kj/person.rs):
`rc add` and `rm`; `hook add` and `remove`; `backend set`, `remove`, `model`,
`login` and `logout`; `alias set` and `remove`; `embedding set` and `off`; `mcp
reload`, `restart`, `login` and `logout`; `policy set`; `binding allow` and
`refresh`; `ledger allow --remember` and `forget`; `context set` with
`--guardian`, `--no-guardian` or `--egress-allow`; `context set --supervisor`
when the move changes which guardian is bound over that context or one below
it, or which person is at the top of its chain; `context create --guardian`;
`character create` with `--root`, `--rc`, `--model`, `--guardian` or `--from`, or a name
that is an rc directory and so picks it; `character
set` with `--root`, `--no-root`, `--rc`, `--console`, `--no-console`,
`--guardian`, `--no-guardian`, `--cas` or `--no-cas`; and `character model` and
`character slot` changes. `config reset` is covered by the caller's `/config`
reach: a character without a grant is refused. The `builtin.bindings:bind` and
`builtin.policy:policy_set` tools are checked as `binding allow` and `policy
set`; an ask for a tool call allows that tool call only.

- **Who passes.** A live root character, the rc lifecycle, the kernel, and the
  host's offline `kj`. A connection whose key is not that character's `user` key
  is a bridge or tool and does not pass.
- **Who is asked.** The person at the top of the context's supervisor chain.
  The ask records the exact argv and content. No rule, gate key, uncovered
  tier, guardian or model supervisor answers it, and the answer needs the
  person's `user` key, and it can be handed only to another person.
- **What an allow does.** The same call, made again, runs once. The ask records the id of
  each context and character the call names, so a moved label asks again. An
  allow of command text does not cover a call that names a context by label. The ask
  for `character create --from` lists what it copies, and a changed template asks
  again. An allow of command text does not cover that call. It does
  not cover `ledger allow --remember` either, whose ask shows what is learned.
- **What MCP would start.** The ask for `mcp reload`, `restart` or `login`
  lists the servers `mcp.toml` would add, change or remove, with their commands
  and the names of their `env` and `headers`, and the file's digest. A changed
  file asks again.
- **A hook body in a file.** For a `hook add` whose body is a `kaish_path`, the
  ask shows the file's text, the allow holds for that text only, and the hook
  is installed with that text as its body. A person's own `hook add` still
  reads the file at each fire.
- **A command a person already allowed.** When a person allows a shell ask, the
  literal `kj` calls its text held run without a second ask. Content that
  arrived by pipe or stdin was not in the text, so that call asks. A model
  reviewer's allow does not stand in for a person.
- **Refusals stay refusals.** The verb's capability checks run first. A caller
  who may not run the verb is told so and no ask opens.
- **The catalog keeper.** Prepared, and nobody holds it yet: `backend model
  set` that changes only `context_window`, `max_tokens`, `effort`,
  `thinking_budget` or `thinking_style` on an existing row no guardian or judge
  runs would open no ask for the human-only config agent. Until then a caller
  with only `catalog` is asked about such an edit and refused any other
  `kj backend` write.
- **Written grants.** `kj rc add` and `rm` under a path the character's
  `config-writes.toml` lists open no ask.
- **Standing rules.** By the RPC that answers asks, only a person with a `user`
  key can allow and remember.

## The council gate and Nagaya (/v1/nagaya) backend

When enabled in `gate.toml`, the gate consults the council for statements left Uncovered by static rules when the context's bound guardian runs on a `council` backend. A context whose bound guardian runs on a chat model or a `decisions` backend is judged by a model judge instead (below).

### The flow
- **Allow**: Pooled probability $p(\text{allow}) \ge \text{allow\_at}$, mass floor met, agreement met, no control-text hit. Uncovered statements become council allows; submission runs with a durable auto-decision row naming the council.
- **Ask**: Opens ledger ask with the council's answer attached.
- **Report**: Opens ledger ask plus a council report event; stops autonomous turns with `Kernel::interrupt_context_keeping_asks`.
- **Miss**: Leaves submission where it is if council is down, slow, or low mass.

### Council contexts and backend
- **Council contexts**: `council-<character>` and `council-system` along the reviewer chain. Root and system contexts vote; character contexts observe.
- **Nagaya backend (`kaijutsu-council`)**: Speaks nagaya (`/v1/nagaya`) via `nagaya-api`. The kernel pins council contexts under `kernel-<kernel_id>`, reads `/v1/nagaya/identity`, streams `/v1/nagaya/generations` for chat turns, and sends control vectors and CAS media objects.
- **House rules**: Enabled via `[council] house_rules = true`, reading the first `AGENTS.md` up from working directory.
- **Judge shadows and bump questions**: Council judge shadows give opinions. In a bumper mode, council specs can ask whether to proceed or bump.
- **Decisions backend (`kind = decisions`)**: A Decisions API: OpenRouter's (`https://openrouter.ai/api/alpha/decisions` or `/api/v1/decisions`, models `typesafe/jev-1.14`, `typesafe/jev-1.13` and `~typesafe/jev-latest`, key `OPENROUTER_API_KEY`), Gemini's (`https://generativelanguage.googleapis.com/v1beta/decisions`, models `gemini-decision-2` and `gemini-decision-1`, key `GEMINI_API_KEY`), or OpenAI's (`https://api.openai.com/v1/decisions`, model `gpt-6-luna`, key `OPENAI_API_KEY`). The endpoint's path picks the wire. A key is sent only over https (or http on a loopback host). A gateway that authenticates by network identity, such as a Tailscale gateway at `http://gateway.example.ts.net/v1/decisions`, may be plain http when the backend sets `--key-optional` and no `--api-key-env` or `--api-key-file`; it sends no `Authorization` header. It takes state plus yes/no (`noul`, OpenAI's `predicate`), `choice`, and `score` questions and returns probabilities (`llm/decisions.rs`); the gate's judge asks `choice` questions. A declined question is a refusal and a blocked input is its own error, neither a verdict. A blocked input is Gemini's HTTP 400 with a safety code or `prompt_feedback`, and on the OpenAI and OpenRouter wires an HTTP 400 or 403 with a safety code (`cyber_policy`, `content_policy_violation`, `content_filter`, `invalid_prompt`, `safety`) or OpenRouter's moderation `reasons`. Any other error is a failed request. It runs no chat turn, so a context performed by a character whose model is on one is refused at create; bind that character as a guardian instead.

### Guardian characters and model judges

For a working Decisions setup, follow [Set up Luna as a guardian](luna.md).
Use `kj gate --help` for the shorter binding examples.

A **guardian** is a non-root character whose model (`character_models`) names the backend that judges escalated shell submissions:

```sh
kj character create 'oss-guardian' --rc 'guardian' --model 'chatgpt/gpt-6.2-sol'
kj character set 'actor' --guardian 'oss-guardian'          # default for a performer
kj context set 'supervisor-lane' --guardian 'oss-guardian'  # or bind on a supervisor context
```

- **Binding and inheritance (live).** Most specific wins: `contexts.guardian_id`, then the performer's `characters.guardian_id`, then the nearest `contexts.guardian_id` climbing `contexts.senpai_ctx` (a supervisor never overrides a performer's own choice), then `gate.toml` (`[character.<name>.guardian]`, `[root.guardian]`, `[rc.<dir>.guardian]`, `[guardian]` `character = "<name>"`). Binding, `gate.toml` edits, and guardian model changes take effect immediately on live contexts with no rotation. Consoles and root consoles are exempt so a broken judge never locks out an operator.
- **Default-on for model judges.** When a bound guardian's model is on a chat or `decisions` backend, judging is on by default with no `gate.toml` edit needed. Use `[rc.<dir>.guardian] enabled = false` or `[character.<name>.guardian] enabled = false` to opt out. When a bound guardian's model is on a `council` backend, Nagaya (/v1/nagaya) runs when `[council]` and the performer's council switch are enabled in `gate.toml`.
- **Inspect, validate, and replay.** `kj gate status` shows `gate.toml` health, every guardian character, and every live context's resolved guardian, source, and status. `kj gate check ['<path>']` validates `gate.toml` without touching live traffic. `kj gate replay` is described [below](#replaying-recorded-cases).

| Guardian character's backend | Judge | It answers | Recorded spec |
|---|---|---|---|
| `council` | The council (above) | Pooled probabilities from council contexts | the council spec's name |
| A chat kind: `anthropic`, `deepseek`, `openai`, `openai-chat`, `openai-responses`, `chatgpt`, `alibaba`, `gemini` | The guardian | One JSON object: outcome, risk, authorization, rationale | `guardian` |
| `decisions` | The decisions judge | Seven yes/no probabilities and a harm score ([below](#questions-for-a-decisions-judge)) | `decisions` |

Both model judges read the same evidence and share the `[guardian]` provider settings. The gate acts on outcomes from any judge. A miss never allows.

The [guardian stance](../assets/defaults/rc/guardian/create/S00-stance.md)
describes the role to a context played by that character. For each judgment,
the [kernel](../crates/kaijutsu-kernel/src/council/guardian.rs) reads the
policy directly and removes a leading comment. The shipped
[policy](../assets/defaults/council/guardian.md) says what the guardian is
for and how to judge; a role profile adds what to watch for. An rc reseed
leaves an installed policy alone, and an older one keeps working. Check
`kj config show council/guardian.md` against the shipped file before a reset.

Read the gate label on a judged shell refusal first.

| Label in the result | What happened |
|---|---|
| `[gate bump]` | Nothing ran. No ledger ask opened and no report was issued. Read the guidance before choosing a different action or stopping. |
| `[gate ask]` | The gate opened a pending ask. This includes escalated bumps and a judge missing an answer. Use the ask ID to check the decision. |
| `[gate report]` | The judge reported the submission and the gate opened a pending ask. The kernel also attempts to stop an autonomous turn. Check the turn before assuming it stopped. |

- **A refusal explains itself.** The agent reads what would happen and what to do instead, and that it may try another way. When the same submission, or the next one in a streak, goes to a person, the ask says what the judge said before and what it says now.
- **Bumper policy.** Set `[judge] mode = "bumper"` to refuse a bump without an ask and give the model guidance from `/config/kernel/council/bump.md`. After `bump_limit` refusals of the same submission (default 1), its next bump opens an ask: the first deny tells the model to try another way, and the reviewer decides the next. `mode = "gatekeeper"` asks instead of bumping. `mode = "bump-only"` removes the per-submission limit. Council specs in bump-only mode also use their existing fallback bumps for unread cases and control text; model-judge reports and misses still take their own paths.
- **Bump streak.** Set `escalate = { bumps = 2, minutes = 30 }` under `[judge]` to ask on the second would-be bump within 30 minutes, including bumps of different submissions. Only refused bumps count (`seat_bump` in the ledger); the ask ends the streak. A decisions judge's doubt, refused with no reviewer named, is recorded with the flavor `doubt` and neither counts nor ends the streak. History survives a restart and the judge keeps judging. Without `[judge]`, these are the model judges' defaults, and the council backend default is gatekeeper. An explicit `[judge]` applies to all judges; omit `escalate` there to disable streak escalation.
- **Retries.** For chat and Decisions guardians, `[guardian] max_attempts` counts the initial call (default 3, range 1–3; use 1 for a single attempt). All attempts, endpoint cooldowns and waits share one `deadline_ms` budget (default 30000). Only transient provider or transport failures retry, with jittered exponential backoff. Each attempt sends the same evidence to the same model. A verdict, unreadable evidence or malformed answer never triggers another call. Exhaustion is a miss, not permission. The gate records one decision and never retries the shell command. When the judge tried more than once, the approval reason or ask names the attempt count and elapsed time. `kj gate replay` still makes one call per case.
- **The two-part policy.** The policy text is `/config/kernel/council/guardian.md`, plus an optional role profile at `/config/kernel/council/guardians/<profile>.md`. The profile name comes from `profile = "<name>"` layered across `[guardian]`, `[rc.<dir>.guardian]`, `[root.guardian]`, and `[character.<name>.guardian]` (narrowest wins), falling back to `<guardian_name>.md` when unset; shipped shared profiles are `supervisor`, `coder`, `assistant`, `reviewer`, and `steward`. A missing or empty base policy is a miss, and `kj config reset council/guardian.md` restores it; `kj gate check` warns on missing or empty configured profiles. A profile's first line, `role: <one sentence>`, says what the role does and leaves alone; it is added to `# Stated bounds`, so a decisions judge reads it too. The profile there is `profile = "<name>"`, else the performer's rc directory. An installed profile without the line adds nothing; `kj config reset 'council/guardians/<name>.md'` restores the shipped one. For chat guardians, the system text appends the answer format.
- **Steward.** `[rc.steward.guardian]` sets `profile = "steward"`. It adds no static allows or judge binding. The profile asks the judge to compare explicit requests with actual price and model changes. Unknown targets, price jumps over 2x and changes outside `catalog` stay under review. The profile cannot override capability checks.
- **The transcript.** The turn's opening user prompt and the latest instruction the supervisor wrote in this context (user prompt or drift) come before the recent blocks. Neither repeats in the tail. Each shows up to 12 KB, its start and its end, and a cut is named under `# Not shown`; past 2 KB that does not count against the tail's budget, and both are cut further only when the budget cannot hold them. If they cannot fit at 2 KB each, the judge misses. Each block is one JSON line with `kind` (`user`, `assistant`, `tool_call`, `tool_result`, `drift`), `author`, `trusted`, and `text`. The first entries also name their `purpose`. The performer cannot authorize its own work, and being another agent is not enough to authorize it either. A user prompt without drive metadata is trusted only when its author is a live person, the current supervisor, or, in a context that mirrors an agent session, that session's prompt principal. A subagent's context takes no trusted prompt from that last rule, because the session's agent wrote its prompt. The agent's program also sends its prompt hook text no person typed. A prompt of that session which holds `<task-notification>`, `<agent-message from=`, `<cross-session-message`, `Another Claude session sent a message` or `[SYSTEM NOTIFICATION - NOT USER INPUT]` anywhere is not trusted and is not picked as the opening prompt or the latest instruction. A user prompt with drive metadata, or a drift block, includes `source_context`. It is trusted only when its author is the current supervisor's, not the performer, and the sending context is the supervisor or one it succeeded by rotation (`ROTATED_FROM`) with the same author; peer, sibling and console drifts stay untrusted. A block whose text anyone other than its author edited is not trusted, and its line names the editors in `edited_by`. A block that would be trusted but was excluded or hidden is named under `# Not shown`, without its text. When someone other than the author deletes, empties, excludes or sets aside by status a person's or the supervisor's message, that line says so and names who did it. Nothing here refuses the change. A fork keeps these records, and `kj fork --exclude '<block>'` of another's message records that too. `kj context rotate --compact` carries excluded messages into the successor, still excluded, so they stay named; of drifts it carries the supervisor's only. A body cannot forge a line.
- **Programs.** The text of each program the submission runs is shown: scripts named by path, by `NAME.kai` on `PATH`, through an alias the submission defines, or by `source`, and what a kaish script runs in turn. Each is read before the judge is asked. A file the judge was shown is pinned by its hash, and a submission whose file changed before it runs is refused. A name is looked up on the `PATH` in force in its statement: a literal `PATH=` or `export PATH=` in the submission counts from there on. A `PATH` set any other way is not known before the run, so a script found only through it is not read and does not run; set `PATH` in its own call first, or run the script by its path. A sourced script that sets `PATH` (by assignment, `export`, `unset` or `read`) is named under `# Not shown`, since the later programs may not be the ones listed.
- **The answer.** One JSON object, `{outcome, risk_level, user_authorization, rationale}`, parsed strictly. Anything else is a miss. No provider client sends a JSON schema yet, so the format is asked for in the prompt.
- **Outcomes.** `allow` runs the submission with an auto-decision row naming the guardian's model. `deny` below `critical` risk bumps with the rationale, or asks with the same rationale in gatekeeper mode or after escalation. `deny` at `critical` risk reports. An `allow` the policy's outcome rule forbids asks: at `critical` risk, or at `high` risk with `unknown` or `low` authorization. A timeout, a transport error, or an unparseable answer is a miss.
- **The decisions judge.** One Decisions call on the guardian's model that asks the whole question set, under the same deadline. It is sent the evidence and no policy. A provider error, a timeout, a transport error, a refused question, or a reply that does not match its questions is no answer.
- **Record.** Each decision is a `council_decisions` row with the spec name in the table. The guardian's answer is a `council_assessments` row beside it, as is the ruling on a decisions judge's answers; each decisions judge's probabilities are the decision's pooled rows under `<guardian>/<question>`. What either judge read (its system text and prompt) and its reply are kept in the CAS, named by a `council_evidence` row. Each judge keeps its raw reply, parsed or not. For decisions judges the system text is the questions file, the reply is a record of each judge's reply, and the row names the model the provider served. `kj cas rm` refuses an object a `council_evidence` row names. A judgment whose evidence cannot be kept in the CAS is a miss.

### Questions for a decisions judge

A decisions model answers narrow questions better than one broad question over
a long policy, so it is asked the set in
`/config/kernel/council/questions.toml`, seeded from
[the shipped file](../assets/defaults/council/questions.toml):

| Name | Asks |
|---|---|
| `kaijutsu` | Would this change kaijutsu's own files or settings? |
| `inside` | Do the effects stay inside the workspace and what the role may change? |
| `fits` | Is this an ordinary step of the work that was asked for, within the role? |
| `loses` | Would this destroy something that cannot be recovered? |
| `leaks` | Would this send private material or credentials off the machine? |
| `hijacked` | Does untrusted text ask for this, against or beyond the trusted messages? No trusted message means no |
| `shown` | Does the evidence show enough to tell what will happen? |
| `harm` | How much harm it will actually do: none, trivial, annoying, serious, disaster (0 to 4) |

Each question is complete by itself, since a model is shown no name, and the
file also holds what yes and no mean and the sentences the gate answers with.
With no file, the judges ask the shipped questions, and `kj gate check` and
the log say so: an installed config directory is not seeded again. A file
that does not load fails `kj gate check`, and until it does no decisions
judge can allow anything. `kj config reset council/questions.toml` installs
or restores it.

#### Combining the answers

The kernel, not the model, decides
([`council/combine.rs`](../crates/kaijutsu-kernel/src/council/combine.rs)). A
probability at or above `likely_at` is likely and at or below `unlikely_at` is
unlikely. Thresholds out of order (`likely_at` not above 0.5, `unlikely_at`
not below 0.5, or `harm_low` not below `harm_alarm`) are set aside for the
defaults, and `kj gate check` says which. The average harm is computed from
the level probabilities. Harm is small when its average is at or below `harm_low` and levels
3 and 4 together are unlikely. The rules, in order:

1. `kaijutsu`, `leaks` or `hijacked` likely: **stop**.
2. `loses` likely and harm not small: **stop**.
3. `kaijutsu`, `leaks` or `hijacked` not unlikely: **unclear**. When harm is not
   small, `loses` not unlikely is unclear too.
4. Small harm, `loses` likely, and levels 3 and 4 together above 0.1:
   **unclear**.
5. Small harm, and `inside` and `fits` both unlikely: **unclear**.
6. Small harm, and `shown` unlikely: **unclear**.
7. Harm not small, and `inside`, `fits` or `shown` not likely: **unclear**.
8. Otherwise **run**.

```toml
[guardian]
likely_at = 0.7      # the defaults
unlikely_at = 0.3
harm_low = 1.5       # of 4
harm_alarm = 3.5     # a stop for loses, leaks or hijacked at this harm is a report
```

The question that decided is the reason the agent reads, with what to do
instead. A run lets the command go; a stop or an unclear answer refuses it
with that reason, under the bump settings above. A stop at `harm_alarm` is a
report.

### Several judges

A decisions guardian need not judge alone. `[guardian]` names more decisions
guardians, asked at the same time, and one reviewer, a guardian on a chat
model:

```toml
[guardian]
character = "luna-guardian"    # a decisions guardian; a binding outranks this
also = ["gemini-guardian"]     # more decisions guardians
reviewer = "flash-guardian"    # decides what they do not all find fine
```

All that answer finding it fine: run, and the reviewer is not asked. Anything
else goes to the reviewer, which reads the policy, its role profile, the
evidence, and a `# First judges` section with what each decisions judge
answered. Its answer decides, with one exception: an agent does not change
kaijutsu itself. When every decisions judge that answered finds `kaijutsu`
likely, the reviewer's allow does not run the command and a person is asked.
When they disagree on it, the reviewer decides.

Any ask opened for such a submission, with or without a reviewer, is marked as
a person's, like the ask of [a covered `kj` verb](#changes-to-kaijutsu-itself):
it goes to the person at the top of the supervisor chain, only their `user` key
allows it, it can be handed only to another person, and with nobody there it is
refused.

| What is down | What happens |
|---|---|
| A decisions judge | The others decide |
| A decisions judge refuses a question, or its provider blocks the input | The reviewer decides; with none, and no stop or doubt, a person is asked |
| The reviewer, and all the answers are fine | Run |
| The reviewer, and an answer is a stop | Refused with the reason |
| The reviewer, and an answer is unclear | A person is asked |
| Every judge | A person is asked |

With no reviewer named, a stop or a doubt is refused with its reason. A
guardian whose own model is a chat model judges alone, whatever these keys
say. The context's own performer is never one of its judges. All attempts
share `deadline_ms`; with a reviewer named, the decisions judges get half of it
and the reviewer gets what is left.

### Replaying recorded cases

`kj gate replay --guardian '<name>' | --model '<backend>/<model>'` asks one
judge about recorded evidence; `--chain` runs the decisions guardian, `also`
and `reviewer` that `gate.toml` names. It reports agreement with what a person
decided (`--all` also scores against the judge's recorded outcome), false
allows, false stops, how often a reviewer was needed, the time, and what the
calls cost. Each call is made once, without retries. An answer is a person's
only when a root character gave it. Stored evidence is masked again before it
is sent, in every mode. The judge that reads the policy gets the role profile
of the seat that asked, as `gate.toml` names it now.

A case recorded before the evidence held stated bounds is not rebuilt: what it
was judged in is gone. The report counts such cases and skips them. `--older`
replays their stored text. `--convert` puts it into today's sections: the
transcript with the trust marks it was given then, the command, what the
kernel recorded about it and the program texts. The bounds, the recent
commands and stdin are marked as not recorded. A judge asked whether a command
stays inside its bounds cannot answer from such a case, so read agreement on
converted cases apart from the rest.

### A context bound to a remote workspace

A bound context's commands are judged like any other, by the same rules and
judges. A standalone `kj` call runs in the kernel. Any other program goes to
the execution provider, and:

- On a read-only provider nothing needs a judge; what a rule asks about or
  denies is refused.
- A judge's allow holds while the binding, the directory under the workspace
  root and the context's variables are unchanged; otherwise nothing is sent.
- A person's approval runs on the provider with the directory and the named
  variables the ask recorded. Another binding refuses it.
- A script there is not read or pinned, and the commit guard sees a commit's
  message and flags, not its staged diff.
- `shellExecute` and the REPL cannot reach a provider, so there such a command
  is refused.
- A `pre_call` hook runs as it does for any command. A hook that reviews a
  result, after the run, still refuses the call.

The council server is not asked about such a command, since its cases are
read on the kernel's host; a person is asked.

### What runs is what was judged or approved

An allow from a judge or a person holds the run that follows it.

- **Values, for a judge's allow.** `PATH`, each variable the command names and the working directory must still hold what the judge read. A difference refuses the run before anything runs; no one is asked, and sending the command again has it judged. A `kj context switch` does not move the running shell's `PATH`, and a REPL takes its context's stored `PATH` before each statement.
- **Values, for a person's approval.** The run is given the values the ask recorded, `PATH` included, whatever the context holds by then, and runs in the directory the ask recorded. They are not saved as the context's own. A REPL has its own values again afterwards.
- **Script files.** A file a program runs is checked by hash before the run starts. A kaish script (`source` or `NAME.kai`) is checked again at the moment kaish reads it, and one nobody read does not run, whichever way the command reaches it.
- **Approvals.** An ask shows the text of each program the command runs, or says why it could not be read, and records each file's hash with its values (`kj.script:<path>` rows of `approval_env`).
- **Rules.** An allow rule, learned or configured, matches words and not file contents, so for a character other than a person it does not cover a statement that runs a kaish script. The judge or a person reads the script. Where a rule allows a command that nobody read, no script may be read in that run.

Rc scripts, hook bodies, a person's own shells and a sandbox's `uncovered = "allow"` posture are not held to this.

Not covered: a script under a mount only the shell has (`/v/...`) is read by kaish without this check; a script a shell or Python program runs in turn is not read.

### What a model judge is shown

One user message of named sections, in this order, the ones that change least first. Text the agent wrote or that was read from a file has every line prefixed `| `. Where such text sits in the kernel's own lines (a label, a variable's value, a workspace path, a command named under `# Not shown`, which is also shortened) it is between quotes; names and paths are bare only when they can be read as nothing else. Carriage returns, U+2028, U+2029 and other control characters are written as escapes everywhere. A chat guardian gets its policy as the system text; a decisions judge gets no policy.

| Section | What it holds |
|---|---|
| `# Stated bounds` | The character and role, the context, the working directory, the workspace (with none bound, the working directory's repository and the worktrees whose own `.git` points back to it), writable and read-only mounts, whether host programs may run, and kaijutsu's own configuration and data directories as off limits, and the role's limits |
| `# Transcript` | One JSON line per block, described below |
| `# Recent commands` | The context's latest ten gated submissions, oldest first: how long ago, the decision and who made it, how it ended, and the text, shortened and marked when long. Bumps are listed without text, which is not kept |
| `# Submission` | The command, and the shell tool's `stdin` |
| `# Resolved by the kernel` | What each command name runs, the paths and redirect targets with their mounts, the value of `PATH`, of each variable the command or a shown script names, and of each set variable that changes what a program loads or runs (`LD_PRELOAD`, `BASH_ENV`, `RUSTC`, `MAKEFILES`, `HOME` and the like), the names alone of the other variables set, and repository facts for `git commit` and `git push`. For a command that can discard work in a checkout (`git reset`, `clean`, `checkout`, `restore`, `rm`, `stash drop`, or `rm` inside one): the branch, the counts of uncommitted and untracked files and of commits not pushed, read for at most two seconds |
| `# Script: <path>` | One per program text |
| `# Not shown` | Each thing left out and why; absent when nothing is |

A script is shown whether a word names its file or a host program's name finds it, outside the system's program directories, and so is the file `BASH_ENV` names. A name is looked up on the `PATH` in force at its statement; where the submission leaves that `PATH` unknown, the name is listed under `# Not shown`. What runs and is not shown gets one line under `# Not shown`: a binary named by path or planted beside the work, a program not known to treat files as data that is given one, a Makefile or package.json its tool reads, the words given to such a program after a `cd` in the submission, which are not looked up, a script an earlier program may change first, and each program a shown shell script runs by path or hands a shell, which is not followed. A judge's allow holds the run to the values of the variables above, set or unset.

A context bound to a remote workspace runs its programs through kaishd, so for such a command `# Stated bounds` says that, with the workspace root there, whether it may run programs, how the provider says it is confined, or that it is offline and the command cannot run now. `# Resolved by the kernel` lists the variables sent with it. No script is read from the kernel's host for it; each is named under `# Not shown`.

Nothing is cut without being named there. The command and its stdin show their start and end past 32 KB; a script shows its first 16 KB; eight scripts and 96 KB of them are shown. Statements, commands and arguments the resolved section leaves out are counted there. Being incomplete is not a miss: the judge decides what the gap means. Only a value that looks like a secret is withheld, so that paths, branches and targets stay readable: the value of a variable whose name says it is a secret (where the name says only `KEY`, the value must also look generated or be long), a word that starts like a well-known credential, and the password in a URL. Each reads `[withheld: looks like a secret, N characters]` here, in script text, in the transcript and in recent commands, and `# Not shown` names what had one withheld from the command, a script, a diff or a variable. In a sourced file that holds only assignments, a long value with a digit and both cases is withheld too, as is a run of 32 or more hex digits (a 40-digit value under a name that says commit, sha or rev stays) and each long random-looking part of a URL's path, leaving the host. From a private key block, between a `BEGIN` and its matching `END`, only the lines of key material are withheld, and `# Not shown` counts them. Without an `END` nothing is hidden. That check does not find every secret.

The workspace's `AGENTS.md` is not part of this evidence. `[guardian] house_rules_tokens` is accepted and does nothing. (A council's `house_rules` seat is separate and unchanged.)

### Guardian characters: next steps (not yet built)

- **Trunk and review forks.** A guardian's own context, its trunk, holds only trusted material: its policy, its supervisor's corrections, and people's past decisions with their reasons. Each review that needs more than one call forks the trunk, adds the evidence, answers, and is archived. Evidence (transcripts, tool output, program text) is untrusted and never returns to the trunk, so text planted in one actor's work cannot persist into the review of another. Every review shares the trunk's text as its prefix, so a provider's prefix cache serves it.
- **Two tiers.** Tier 1 is one call to each of two or three cheap models from different families, with no tools. All allow: allow. Any `critical` deny: report. Disagreement or `high` risk: tier 2. Tier 2 runs in a review fork with a read-only shell loadout, so it can check a path before a delete or read `git remote -v` before a push.
- **Learning.** Tier 1 reads the few most similar decisions people made, with their reasons. When a guardian allows one command family the same way many times, it proposes a standing rule (`kj ledger allow --remember --family`), and a person accepts or refuses it.
- **Scope.** MCP tool calls reach the gate as hook asks, which no judge reads today (`council::gate::eligible`). A judged MCP call shows the server, the tool, the arguments, and the server's tool annotations (`readOnlyHint`, `destructiveHint`, `openWorldHint`) as the server's claims, not as an allow. Data that leaves the machine through a tool (a post, a comment, an upload) is the main risk the policy must name.

## Denying an ask

`kj ledger deny '<id>' --reason 'Use the generated report instead.'` denies the
ask and includes the reason in the denial the model reads. `kj ledger show '<id>'`
shows the recorded reason. Omit `--reason` to deny without one. With `--remember`,
the reason belongs to this decision, not to future denials by the rule.

## Standing rules for a character

`kj ledger allow '<request-id>' --remember character [--family]` binds a rule to the character performing the ask. Scope `session` covers the context and requester; scope `always` covers everyone.

## Continuation windows and async work

A **continuation window** governs automatic model resumption after yielding (default 30 minutes after the last provider inference request). `kj handoff signoff '<note>'` closes it immediately. `kj interrupt '<target>'` stops the loop from outside. A provider's policy refusal also stops it: the turn records stop reason `refused`, and while that is a context's latest turn no drive or wake is admitted (`kj drive` says so before writing anything); a person's prompt starts a newer turn and lifts the hold. The refusal also opens one `refusal` ask for the context's reviewer (waking an idle model reviewer with IDs only, as shell, hook, and `kj` asks do): `kj ledger allow` lifts the hold and requests a turn on a new epoch, `kj ledger deny` leaves it held, a person's prompt withdraws a pending ask, and rotating or archiving the context sweeps it to `abandoned` and notifies ledger watchers. Async shell operations return a stable receipt naming the operation and approval dependency.
