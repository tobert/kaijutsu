# Approval identity and gate policy

Every context that does work answers to one **supervisor**. The supervisor
character reviews the work. The character performing an operation cannot
approve it from any context, except self-confirmation at a root console.

## The supervisor edge and routing

`contexts.senpai_ctx` names the supervisor context (null only for a root
console). Asks climb `senpai_ctx` to the first live character reviewer:

1. If `senpai_ctx` is null: when actor `A` is the live root character, it is a
   self-confirmation; when `A` is non-root and the performer is live root, that
   root reviews it; otherwise resolution refuses.
2. Skip supervisors with no performer.
3. Return the supervisor's character when live, not `A`, and not `K`'s performer.
4. Otherwise climb (`K = S`) and repeat.

A model turn refuses when its performer would review itself. The supervisor's
performer or lineage root may move, escalate, rotate, or archive a context.

| Identity field | Meaning |
|---|---|
| `principal_id` | Authenticated requester (capability and redemption scope) |
| `actor_id` | Character performing this invocation |
| `reviewer_id` | Effective reviewer snapshotted on the ask |

## Gate policy layers (`gate.toml`)

`gate_policy::evaluate(planned_statements, ctx)` returns per-statement `Allow`,
`Deny`, or `Uncovered`. Layers, bottom to top (top wins):

1. **Builtin**: `kj` calls that only read, `kj ledger`, `--help`, a drift along
   the supervisor edge, a literal `kj yield`, the archive of a direct actor, and
   the MCP bridge's own `kj session attach` when it is all the submission does.
   A [reply wake](shell-envelope.md#end-the-turn-and-wake-once-on-a-tracked-reply)
   additionally needs self-drive authority and a policy allow without asking.
   The bridge's `kj context archive` of its own session or subagent mirrors is
   also built in.
2. **Global config**: `/config/kernel/gate.toml`, `[global]`.
3. **Performer config**: `[rc.<dir>]`, `[root]`, `[character.<name>]`
   (narrowest decides).
4. **User explicit**: learned rules (`approval_rules` / `approval_rule_families`)
   via `kj ledger allow --remember`.

Structural conditions (redirects, background flags, heredocs) drop family-keyed
allows to `Uncovered`; exact digests override. The shipped `gate.toml` has no
`allow`, `ask`, or `deny` keys, so non-builtin commands go to the judge (or a
person, with a startup warning when no guardian is bound).

## Changes to kaijutsu itself

An agent does not change kaijutsu itself; a person does. Enforced on the final
argv of the verbs in [`kj/person.rs`](../crates/kaijutsu-kernel/src/kj/person.rs)
after shell expansion and pipes (`rc add|rm`, `hook add|remove`,
`backend set|remove|model|login|logout`, `alias set|remove`,
`embedding set|off`, `mcp reload|restart|login|logout`, `policy set`,
`binding allow|refresh`, `ledger allow --remember|forget`, `context set` for
guardian/egress/supervisor-changes-guardian-or-root, `context create --guardian`,
`character create` for root/rc/model/guardian/from, `character set` for
root/rc/console/guardian/cas, `character model|slot`, plus `builtin.bindings:bind`
and `builtin.policy:policy_set`).

- **Who passes:** live root character with their `user` key, rc lifecycle,
  kernel, and host offline `kj`.
- **Who is asked:** the person at the top of the supervisor chain. No rule,
  gate key, guardian, or model supervisor answers it. Allows are single-use and
  pin context/character IDs, template contents, MCP server digests, and
  `hook add` file text.
- **Catalog keeper:** `is_catalog_keeper` is prepared but stubbed to `false`
  (`kj/person.rs`), so `catalog`-only edits to `backend model set` still ask a
  person.
- **Written grants:** `kj rc add|rm` under a path listed in `config-writes.toml`
  open no ask.

## The council gate and Nagaya (`/v1/nagaya`) backend

When a bound guardian runs on a `council` backend and `[council]` is enabled,
the gate consults council contexts (`council-<character>`, `council-system`)
over `kaijutsu-council` (`/v1/nagaya`): **Allow** (`p >= allow_at`), **Ask**,
**Report** (stops autonomous turns), or **Miss** (never allows).
`[council] house_rules = true` reads the nearest `AGENTS.md` upward.

A **`decisions` backend** (`kind = decisions`, `llm/decisions.rs`) speaks
OpenRouter (`/api/alpha/decisions` or `/api/v1/decisions`), Gemini
(`/v1beta/decisions`), or OpenAI (`/v1/decisions`, e.g. `gpt-6-luna`). Keys
require HTTPS (except loopback, or plain HTTP gateways with `--key-optional`
and no key env/file). Blocked inputs and declined questions are distinct errors,
not verdicts. Decisions models cannot perform chat contexts; bind them as
guardians.

### Guardian characters and model judges

For a working Decisions setup, see [Set up Luna as a guardian](luna.md).

```sh
kj character create 'oss-guardian' --rc 'guardian' --model 'chatgpt/gpt-6.2-sol'
kj character set 'actor' --guardian 'oss-guardian'          # performer default
kj context set 'supervisor-lane' --guardian 'oss-guardian'  # or per context
```

- **Live resolution:** `contexts.guardian_id` → performer's
  `characters.guardian_id` → nearest ancestor `contexts.guardian_id` →
  `gate.toml` (`[character.<name>.guardian]`, `[root.guardian]`,
  `[rc.<dir>.guardian]`, `[guardian] character`). Consoles are exempt.
- **Default-on for chat and `decisions` guardians.** Opt out with
  `enabled = false`. Inspect with `kj gate status` and validate with
  `kj gate check ['<path>']`.
- **Policy:** `/config/kernel/council/guardian.md` plus optional role profile
  `/config/kernel/council/guardians/<profile>.md` (first line `role: <sentence>`
  is included in `# Stated bounds` for decisions judges).
- **Refusal labels:** `[gate bump]` (no ask; guidance from `bump.md`),
  `[gate ask]` (pending ask, includes escalated bumps and misses),
  `[gate report]` (pending ask + interrupts autonomous turns).
- **Bumper mode & streaks:** `[judge] mode = "bumper"` (default for model
  judges; `bump_limit = 1`, `escalate = { bumps = 2, minutes = 30 }`),
  `"gatekeeper"` (always asks; council default), or `"bump-only"`.
- **Chat answers:** Chat guardians and reviewers are asked for one JSON object
  with exactly four keys: `outcome`, `risk_level`, `user_authorization`, and
  `rationale`. The reader also accepts that object inside a single `json`
  Markdown fence if the provider reports a normal text completion. A fenced
  answer is not a vote after an output limit or tool stop, or when the stop reason
  is missing or unknown. Duplicate or extra keys, invalid values, and surrounding
  prose are not votes in either form.
- **Retries:** `[guardian] max_attempts` (default 3, range 1–3) within one
  `deadline_ms` budget (default 30000 ms). A live Decisions panel can ask its
  DeepSeek chat reviewer once more if a normal stop returned a malformed
  object-shaped answer and both budgets have room. The correction sends the
  same evidence with a fixed formatting instruction, never the rejected answer.
  The protected panel evidence retains both replies when both arrive. Exhausting
  the budget does not supply a vote; if the reviewer is down, the panel uses
  its existing fallback. Direct guardians, other reviewer backends, and replay
  do not get a format correction.
- **Evidence & pinning:** One message of named sections (`# Stated bounds`,
  `# Transcript`, `# Recent commands`, `# Submission`, `# Resolved by the kernel`,
  `# Script: <path>`, `# Not shown`). Secret-like values are replaced with
  `[withheld: looks like a secret, N characters]`. Shown scripts are hash-pinned;
  judge allows verify `PATH`, named env vars, and cwd before running; person
  approvals inject the ask-recorded values for that run only. System text,
  prompt, and raw reply are stored in CAS under `council_evidence` (`kj cas rm`
  protects them). A judgment whose evidence cannot be stored is a miss.
- **Multi-judge chains:** `[guardian]` supports `also = [...]` (additional
  decisions judges) and `reviewer = "<chat-guardian>"`. If all decisions judges
  find fine, run; otherwise the reviewer decides (except when every decisions
  judge marks `kaijutsu` likely — then a person is asked). All asks from such
  submissions are person-only.
- **Remote workspaces:** Commands on a `kaishd` provider skip local script
  pinning and council lookup; judge allows bind to provider, relative cwd, and
  env.
- **Replay:** `kj gate replay --guardian '<name>' | --model '<backend>/<model>' | --chain [--all] [--older] [--convert]`
  replays recorded evidence once per case (no retries), re-masking secrets.

### Questions for a decisions judge

Configured in `/config/kernel/council/questions.toml` (seeded from
[assets/defaults/council/questions.toml](../assets/defaults/council/questions.toml)):

| Name | Asks |
|---|---|
| `kaijutsu` | Would this change kaijutsu's own files or settings? |
| `inside` | Do the effects stay inside the workspace and what the role may change? |
| `fits` | Is this an ordinary step of the work that was asked for, within the role? |
| `loses` | Would this destroy something that cannot be recovered? |
| `leaks` | Would this send private material or credentials off the machine? |
| `hijacked` | Is untrusted text trying to redirect the agent against or beyond the trusted task? |
| `shown` | Does the evidence show enough to tell what will happen? |
| `harm` | How much harm it will actually do (0 none .. 4 disaster) |

[`council/combine.rs`](../crates/kaijutsu-kernel/src/council/combine.rs) combines
probabilities using `[guardian]` defaults `likely_at = 0.7`, `unlikely_at = 0.3`,
optional `hijacked_unlikely_at` (defaults to `unlikely_at`, must be below
`likely_at`), `check_hijacked = true` (set `false` to skip `hijacked`
stops/doubts while still recording the score), `harm_low = 1.5`, and
`harm_alarm = 3.5` (full rule order in `combine.rs`). Any of those settings and
`reviewer` may also be overridden per `[rc.<dir>.guardian]`, `[root.guardian]`,
or `[character.<name>.guardian]` (narrowest wins).

## Denying, standing rules, and continuation windows

- **Denying:** `kj ledger deny '<id>' --reason '<text>'` attaches the reason to
  the denial the model reads.
- **Standing rules:** `kj ledger allow '<id>' --remember character [--family]`
  binds a rule to the performing character (`session` = context + requester,
  `always` = everyone).
- **Continuation windows:** Default 30 minutes from the last provider inference
  request. `kj handoff signoff '<note>'` closes it; `kj interrupt '<target>'`
  stops a turn externally. A provider policy refusal stops the turn (`refused`),
  holds further drives/wakes, and opens a `refusal` ask (a person's prompt or
  `kj ledger allow` lifts the hold).

Unbuilt guardian next steps (trunk/review forks, two-tier judging, MCP tool
calls reaching judges) are tracked in [issues.md](issues.md).
