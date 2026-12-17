# Astra as daily senpai and one human console

This is the working plan. Check off a step when its evidence is recorded here.
Part 1 runs in Codex. Amy and Astra will pick up Part 2 inside Kaijutsu.
Research baseline on 2026-12-13 was [Codex ef5c0178b7](https://github.com/openai/codex/tree/ef5c0178b7/codex-rs).
On 2026-12-14 Zorak upgraded from `7bd995d7` to `f23c790b` for the server,
CLI, TUI and MCP. The external verifier checked the first restart before
console consolidation. Cold startup exceeded the CLI's 15-second timeout.
Check readiness over SSH before diagnosing a failed restart. A second
stopped backup preceded consolidation. We refreshed 16 historical rc
defaults and the guardian prompt, preserved the protected Storyteller
rotation prompt and left local gate rules intact.

## Part 1 — Bring Astra home from Codex

Amy operates the kernel from one privileged seat, `console/console`.
Astra coordinates daily work in a separate context. This is the target
arrangement for the handoff. Finish the console transition before Part 2.

```text
console/console · Amy operates and reviews
└── astra · daily senpai
    ├── banto · watches and reports
    ├── senpai · project lead
    │   └── kohai · bounded assignment
    └── kohai · direct assignment
```

Keep Astra subject to guardian review. The human console owns recovery.

### 1. Establish an ordinary turn

- [x] Drive an ephemeral kernel through its client with synthetic Responses
  fixtures. Check a tool call, its result, a follow-up, usage, encrypted
  reasoning replay, a mid-turn drift, and refusal handling. Exercise HTTP
  and WebSocket continuation separately. Check the actual request body.
  The plan transport tests cover HTTP, WebSocket tool continuation, lost
  responses and rejected continuations. The gateway tests inspect both HTTP
  bodies. The [SSH fixture](../crates/kaijutsu-server/tests/astra_responses_wire.rs)
  holds a shell call for review, pushes a drift, then releases the tool.
  The next HTTP request retained encrypted reasoning and included the
  result and drift. The following turn dropped that reasoning and displayed
  a scripted refusal. The WebSocket test checks the continuation delta.
- [x] Run a small live check on `gpt-plan/gpt-6.3-astra` with a synthetic
  task and a harmless tool. Record the route, result, usage and cache counts.
  Keep raw prompts, credentials and traces out of the repository.
  The new Astra character used the existing senpai rc for the baseline.
  After sign-in, one `date +%s` call waited for its reviewer and returned the
  exact result. The next turn added 17 correctly without another tool call.
  The kernel reported 2176 cached tokens of 2360 input, eight output tokens
  and 0.87% fill on a 272000-token window. Transport was not observed.
- [x] Configure the standard 272000-token window. Show unknown fill when
  usage or the window is missing. Check rotation with fresh character slots.
  The catalog lists 95% effective capacity and an 872000 maximum. Verify
  route support before offering extended context. The live baseline used
  272000. A disposable kernel rotated Astra with the same performer, model
  and senpai. The dock and TUI tests cover an absent denominator.

### 2. Make request behavior explicit

- [x] Keep [backend configuration](../crates/kaijutsu-kernel/src/llm/config.rs)
  in the existing database. Select the API and dialect independently of the
  hostname. Reuse the Responses builder and decoder across plan authentication
  and configurable OpenAI endpoints. Keep Chat Completions available with
  OpenAI's `max_completion_tokens` and `reasoning_effort` where selected.
  Test generic endpoints too. Surface a rejected combination without switching
  routes or dropping a setting. The new backend kinds are `openai-chat`
  and `openai-responses`. Loopback tests cover the two HTTP request bodies,
  stream termination and absence of a bearer on a keyless gateway.
- [ ] Exercise Aperture with synthetic data. Check the allowed model name,
  authentication policy, streaming, tools, session correlation, cache behavior,
  errors and replay on the actual deployment before switching at work.
  [Aperture configuration](https://tailscale.com/docs/aperture/how-to/use-openai)
  requires explicit Responses support. Start with HTTP. Test WebSockets only
  where offered. Keep work state, credentials, memory and fixtures local.
  Preserve an explicit failure if the configured route is unavailable.
- [x] Keep capabilities and defaults on the backend model, preferences on the
  character and resolved settings on context slots. Expose their provenance in
  `kj`. Start with explicit configuration. Consider catalog refresh only where
  reliable metadata exists and keep operator overrides intact.
  Try medium effort, medium verbosity and no reasoning summary. The account
  default for effort was medium, the bundled default low, and both advertised
  low verbosity. Check actual behavior with Amy.
  `kj backend show gpt-plan` shows the model window. `kj character show astra`
  shows preferences. `kj context info astra` shows the copied settings.
  Comparing them explains current differences. A slot retains resolved
  values through later config edits, with no historical record of which
  layer supplied each value. The client test covers inherited and explicit
  effort on separate contexts.
- [x] Guard the two Codex mode names on Responses. Codex resolves `ultra`
  to xhigh for this model and `persistent` to disabled, with separate runtime
  behavior. Sending the strings verbatim or just translating them cannot
  provide delegation or persistence. Tests reject both before network I/O.

For a gateway with network identity, choose the kind the operator enabled.
These examples use separate backend names so each choice stays visible.
Only configure the routes the deployment supports.

```sh
kj backend set 'gateway' --kind 'openai-responses' --base-url 'http://gateway.example/v1' --key-optional
kj backend set 'gateway-chat' --kind 'openai-chat' --base-url 'http://gateway.example/v1' --key-optional
kj backend model set 'gateway' 'gpt-6.3-astra' --context-window 272000 --max-tokens 16384
```

Check both limits against the deployment. For a keyed gateway use HTTPS
and a key source. The generic `openai` backend also rejects remote HTTP
with a configured key. Omit user information, queries and fragments from
all three base URLs. Keep the ChatGPT plan login on its own backend.

### 3. Give Astra a character and a working team

- [x] Reuse the shared [senpai environment and rc lifecycle](rc.md) in an
  Astra rc directory, under Astra's own stance (`create/S00-stance.md`).
  Personalize the stance locally by editing the installed file and adding
  `S00-stance.md.keep` beside it. Keep exploration, proposed changes and authorized execution
  distinguishable. Include kaish, review, steering, progress and handoff
  conventions. Check gate inheritance, loadout and emitted tool schemas.
  Binding tests and a disposable bootstrap verified the shared senpai
  loadout and Astra stance. Existing installations retain their local gate.
  Compare its `[rc.senpai]` and the shipped `[rc.astra]` before granting
  automatic approvals. The SSH fixture checks the shell definition on
  the wire and drives a child through the shipped gate.
- [ ] Create the initial team as the person using the existing character
  and context commands. Adapt the [pair recipe](../assets/defaults/rc/lib/recipes/pair.kai)
  if repeated setup warrants it. A senpai without operator authority can
  create only characters with the kohai rc directory. Pre-create banto and
  project leads and verify Astra can direct her immediate children. Reserve
  privileged recovery and policy changes for the human console. Test reviewer
  routing and ensure Astra cannot approve her own asks through delegation.
  A disposable kernel completed one Astra-to-banto drive and kept the
  reviewer relationship through rotation and reconnect. The live drive
  predated Luna. Amy allowed it once and banto returned 42. Check indirect review loops
  before enabling continuous operation.
- [ ] Try one tactical senpai on `gpt-plan/gpt-6.3-astra` at low effort.
  Keep the `senpai` rc directory and Luna. Give it one objective, a write
  scope, an acceptance check and an escalation path. Daily Astra keeps
  priorities and human decisions. Compare plan contention and review
  quality with DeepSeek Pro before enabling concurrent project leads.
  Amy rotated the existing senpai. Both live model and distill slots
  showed low effort on Astra 6.3. Luna remained active. The lead now
  answers to Astra. For each initiative, give the lead kohai.
  Send decisions, evidence, unresolved risks and references up
  the chain. Keep detailed working transcripts with the team doing the
  work. Try DeepSeek V4 as kohai first, then compare Terra and Sol.
- [ ] Try an economical banto model independently of Astra. Candidates are
  local Inkling 2 Mini, DeepSeek Flash and GPT Terra. Measure tool reliability,
  correct handling of asks, idle cost and false wakes. The rotated banto
  has drift, drive and senpai authority with no binding administration.
  Review the local gate before leaving a small model unattended.
  The shipped banto retains scoped coordination, observation and a gated
  shell. Check indirect writes and delegation separately.
  First choice for banto is direct DeepSeek Flash, high effort and a 16384
  output limit. Leave automatic supervision off until the wake tests pass.
  In a disposable live banto context Flash reported both counts from
  `kj system status` exactly. A second check stopped after a single Luna
  bump on `date +%s`. Flash correctly said nothing ran but called the
  bump a report. The ledger showed 0.79 allow against a 0.90 threshold.
  Both shell paths now label the outcome explicitly. A regression test
  reproduces that decision and confirms no ask opened and nothing ran.
  Both turns together used four calls, 19688 input tokens (14848 cached)
  and 251 output. No wake track was attached. Check idle cost in Part 2.
- [ ] Show the kernel, performer, route, effective effort, context fill and
  pending work in the TUI and Bevy app. Reuse existing RPC facts such as
  `context_used_pct`, shared presentation and [input actions](input.md).
  Distinguish a running turn, a pending ask and a verified wait. Test steering,
  interruption, reconnect and rotation from the client Amy uses.
  The RPC now carries resolved effort and turn liveness. The focused client
  run passed 110 tests including a PTY attach during a turn, Ctrl+C with
  no start event, and Bevy dock layout under width pressure. Verify both
  displays on the next staged upgrade. A live Bevy session is still due.
  Both clients now track overlapping starts by turn ID and ignore stale
  snapshots. Interactive turns publish their start on admission, except
  when input joins a running turn. The follow-up passed 191 focused tests.

For the local plan route, sign in with `kj backend login 'gpt-plan'` first.
Create Astra only if bootstrap did not already create the character.
Inspect the current slot before replacing it. The last command runs from
the person's root console and leaves the current console selected.

```sh
kj backend model set 'gpt-plan' 'gpt-6.3-astra' --context-window 272000
kj character create 'astra' --rc 'astra'
kj character model set 'astra' 'gpt-plan/gpt-6.3-astra' --effort 'medium' --verbosity 'medium' --reasoning-summary 'none'
kj context create 'astra' --name 'astra'
```

### 4. Rehearse deployment and the handoff

The [operating guide](operating.md) covers systemd, launchd and containers.
The inspected Linux user unit runs the debug server directly. A build in
that location can change the next restart. The development container's
[launcher](../contrib/agent-dev/kaijutsu-run) already promotes staged binaries,
records hashes and restores the previous set after repeated early crashes.
That wrapper is specific to the container. Its rollback leaves the database
in place. The GUI runner controls the app only.

- [ ] Have Astra prepare and review a candidate from a known revision in an
  isolated target. Stage a manifest with hashes, required clients, schema
  compatibility and rc differences. Check active work with `kj system status`
  and `kj system ps`, including the requesting turn. Inspect receipts and
  outstanding asks. Defer a disruptive restart while another player is busy.
  Use the [external verifier](../contrib/deploy-check.md) from an independent
  session. The first home deployment preceded this tool. The next candidate
  stays staged while an ask is open. The verifier refused to prepare a
  manifest on the live kernel. `kj system ps` confirmed the outstanding
  Astra drive. Repeat preparation after the reviewer settles it and the
  turn finishes.

  The workspace run passed 11236 tests and ignored 35. Its one failure
  exposed a race when two Ctrl+Z presses arrived before kaish opened.
  After the fix all 63 terminal tests passed, including a single write
  containing both presses. All 11 deployment checker tests passed.
- [x] Use a host service manager or independent launcher for the approved
  restart. Let the requesting turn finish after writing the handoff. A shell
  job owned by the stopping kernel cannot reliably verify its replacement.
  Rehearse on disposable state first. Preserve the original quiesce state.
  `kj system quiesce` prevents new turns across restarts while allowing writes.
  Drain existing work, stop, back up kernel and auth databases with sidecars
  and affected config, then install. Review `kaijutsu-server rc reseed`
  differences while stopped. Keep local overrides.
- [ ] Verify revision, SSH/RPC connectivity, database health, console identity
  and pending work from outside the restarted kernel. Resume only a hold this
  deployment owns. Check a harmless turn and reconnect both clients. Exercise
  failed startup and an incompatible migration. Retain recovery evidence and
  require a compatible database or an explicit restore decision before reverting
  binaries. Give Amy an independent recovery path if Astra cannot start.
  Disposable verifier tests cover a stopped service after startup failure,
  WAL-only migration, missing sidecars, modified backup, incorrect holds,
  unmatched console, and a manual restore. Conditional acquisition and
  release passed the Rust and host checks. Follow the [first upgrade
  procedure](../contrib/deploy-check.md#first-upgrade-from-a-kernel-without-conditional-holds)
  on the installed server. No live failure was induced.

**Exit check.** Amy can start in the Astra context, delegate, steer, verify a
result, rotate and reconnect after a rehearsed upgrade. Record the revision,
tests, remaining route limitations and next action below. The work deployment
has its own acceptance check and need not block the home handoff.

### Home handoff · 2026-12-13

Open `kaijutsu-tui --context astra` to try the new context. Amy's existing
console remains selected on her character. Run `kj context info astra --json`
and check `kohai` for banto. The fork count describes provenance. Read this
file with Amy before beginning Part 2.

- The final workspace run passed 11,248 tests with 35 ignored. SSH
  delegation preserved the sending context across lead rotation and
  reconnect. The guardian distinguished two contexts played by one
  character. Self-drives kept their plain model prompts.
- Fable 5.2 compared the original stance and proposal. Carbon reviewed
  the assembled role instructions. DeepSeek checked the source attribution
  and trust rules. After reseeding, all three roles rotated with full
  conversation migration. We inspected their effective prompts. The TUI
  attached to Astra and MCP reconnected. On the first supervised drive
  Luna scored the request at 0.86 against 0.90 and stopped it without
  opening an ask. The local gate lacked the shipped Astra drive rule.
- A disposable bootstrap and rotation preceded local deployment. The external
  client found no active turns or asks, quiesced the kernel and verified the
  same hold through SSH after the service restart. Both stopped database
  backups passed SQLite quick checks with their WALs. The gate was unchanged.
  Reseeding installed 30 files. Two environment prompts still matching old
  defaults were updated separately. Other differences stayed in place.
- Both new contexts ran 13 create scripts successfully. Astra used the plan
  route and sent a single `kj drive banto --if-idle`. The installed gate
  routed it to Amy. Her one-time approval completed the drive. Banto answers to Astra
  and returned 71 for 83 minus 12 on an independent direct DeepSeek Flash
  turn. Neither context has a scheduled wake.
- Next, try steering and reconnecting
  from the clients, and agree on the local Astra gate. Test the work gateway
  separately. Promotion and rollback remain human decisions.

### 5. Give Amy one console before the handoff

**Always available, idle by default.** Amy can operate the kernel, read the
ledger and recover a failed deployment even with every model offline.
Only an explicit human request can start console inference. There is no
auto mode. An unanswered ask is expected and stays visible.

[Bootstrap and consolidation](character.md#one-human-console) keep
`root_ctx` as the human console. On a new kernel both the character and
the label default to `console`. Older kernels may still point at a model
seat via `console_ctx`. Upgrading the executable leaves both seats intact.
Run consolidation separately after the deployment verifier has finished.

- [x] Inventory the old names. The Unix account supplies paths. SSH resolves
  a key to a stable principal. The old root character and shell have their
  own names, while the old `console` is a different context. Consolidation
  requires the owner and exact model context ID. Keep old IDs for history,
  update named configuration explicitly and refuse collisions. Avoid global
  aliases for personal names. A second person's console keeps its own name.
- [x] Exercise a fresh human shell over SSH. Reject drive and ping, rotate
  without a model and reconnect. Verify a stopped-server consolidation on
  disposable state using the existing key. Preserve the principal, human
  shell and hub IDs. The operation refuses unsettled requests.
- [x] Rehearse consolidation on a private copy of the Zorak backup. SQLite
  passed its quick check. The principal, human context and MCP hub retained
  their IDs. Context, operation, approval, shell receipt and turn counts
  stayed constant. A repeat attempt refused.
- [x] Inject a SQLite failure at the final rename. Verify rollback of all
  labels, archive flags and parent links. Restore the original backup to
  a separate directory and repeat the identity and integrity checks.
- [x] Consolidate the live console. The original key reconnected as
  `console` and released the same maintenance hold. The old model seat
  is archived. The principal, human shell and MCP hub kept their IDs.
  SQLite passed its quick check with 1,343 contexts and 22,962 approvals.
- [ ] Resolve pending requests with Amy and keep recovery outside the kernel.
  Preserve history through genesis. Review inactive MCP sessions and backup
  retention separately. Rotate the SSH key after verifying the existing login.
- [ ] Enforce human activation at kernel turn admission. Reject `kj drive`
  (including self, operator and `--if-idle`) and `kj ping` before writing
  input or scheduling work. Suppress tick wakes, completion continuations
  and automatic retries. Drift, ledger decisions and job receipts can arrive
  without starting inference. Test through SSH/RPC and MCP, including a
  model using the same Unix account. Idle operation consumes zero tokens.
- [ ] Keep privileged shell and review controls usable without a model.
  Route sensitive actions proposed by a console model to Amy's ledger.
  A model cannot act as Amy, answer its own requests or change its approval
  rules. Test that a human decision releases only the reviewed action once.
  Keep high-friction review here. Audit banto's operator, execution,
  configuration and system grants before enabling watches. Check indirect
  access through delegation and the shared host account.
- [ ] Make stop immediate and rotation routine in both clients. One stop
  cancels the current model turn, prevents queued restarts and shows any
  independently running jobs. Keep pending reviews accessible. Rotate with
  one action, follow the successor, preserve reviewer routing and restore
  the idle shell after reconnect. Test during streaming, a held ask, a late
  result and a disconnected client. Rotation itself spends no model tokens.
- [ ] Later, let Amy choose Astra or Sol for one explicitly requested
  console turn. Show the active model, its proposed actions and how to stop
  it. Return to idle on completion or cancellation. Keep the everyday
  Astra context and its guardian independent of this selection.

## Part 2 — Develop supervision from inside Kaijutsu

### First initiative trial

Use a native `rg` as the first delegation exercise. Have senpai inventory
the existing kaish `grep` implementation and the earlier embedding trial.
Agree on a sample of everyday commands before measuring 80% coverage.
Check ignore rules, filtering, stdin, exit status, line numbers, structured
output and mounted paths. Compare core kaish, kaish-extras and Kaijutsu
integration before choosing a home. Return a recommendation, a small
verified slice and links to the checks.

### 6. Compose and test guardian policies

#### Zorak review on 2026-12-14

Use [Set up Luna as a guardian](luna.md) for the commands. The live
guardian uses the shipped base policy with no Luna profile. The key
comes from a server-local file. The console remains exempt.

| Setting | Shipped | Zorak |
|---|---|---|
| Model judge mode | Bumper | Gatekeeper for all judges |
| Decisions allow threshold and deadline | 0.90 and 30 seconds | Same |
| Astra | Static rules include drive, drift, rotation and board management | No Astra section. Uncovered actions reach Luna |
| Senpai and Bantō | Both allow drive, rotation and drift | Both allow drive and retain older price rules. Bantō also retains create and fork rules |

These are static rules. They grant no missing capability. Review the old
price, create and fork entries before enabling watches. The live gate also
warns about an unused `rc.coder` section. Preserve local policy when updating
rc files. Replacing the whole gate would change which actions Luna sees.

Four actions in Astra chose allow at 0.86, 0.71, 0.86 and 0.89. Bumper
mode stopped each without an ask. Amy selected gatekeeper to route those
cases to the reviewer. We verified the active mode and unchanged threshold.
The first two recorded Luna decisions after the switch both reached the
ledger and were approved. One chose allow at 0.82 and one chose ask.

#### Remaining checks and evidence

- [x] Give Bantō (番頭（ばんとう）, character `banto`) a dedicated working
  directory. Keep its short `AGENTS.md` under human review. The guardian
  reads the nearest one from the persisted working directory and treats it
  as trusted. After rotation, a console-driven DeepSeek Flash clock check
  succeeded and Astra received the report by drift. Luna's saved evidence
  included the workspace rules. Bantō's own rendered prompt omitted them.
  Keep personal paths in the local handoff.
  The earlier time probe had no house rules. Its evidence showed the
  character, builtin, arguments and transcript, including an earlier task,
  but omitted the watch duties and effective bindings. Compare with a
  single-task transcript before considering any threshold change.

- [x] Bind `luna-guardian` to astra, senpai, kohai and banto. On the home
  kernel `kj gate status` reported all four active on
  `openai-decisions/gpt-6-luna`. The existing console stayed exempt. Senpai
  rotated with `--migrate --drop none`, retained its kohai and lost operator
  authority. A disposable DeepSeek kohai ran `date +%s` with a recorded pass.
  Luna and Jev agreed on two synthetic questions covering inspection and
  overwrite. The Decisions backend uses separate API billing from the plan.
- [ ] Write a common policy for evidence, authorization, uncertainty, risk
  and outcomes. Try two small profiles, development for repository work
  and delegation, operations for services, configuration and recovery.
  Start with [the existing loader](approval-identity.md) and named guardian
  profiles. Keep output formats in the chat and Decisions adapters.
  A profile cannot grant a missing capability or waive a human review.
- [ ] Compare the installed and shipped policies, including staged diffs.
  Retain attribution for adapted material. Test missing evidence, conflicting
  instructions, a self-approval attempt and an interrupted deployment.
  Use `kj gate replay` on synthetic or approved examples with human verdicts.
  Compare Luna and Jev on false allows, unnecessary asks, latency and cost.
  Keep workplace evidence local. Review differences before replacing policy.

### 7. Exercise the wakes we already have

| Existing mechanism | Use and limit |
|---|---|
| `kj ping '<ctx>'` | Coalescing worker wake. Consoles and characters refusing pings reject it. |
| `kj drive '<ctx>' --if-idle` | Admit one turn when idle. A busy target gets no queued prompt. |
| Drift and kohai `done` | Carry the report durably. The shipped kohai also tries to drive its senpai. Drift alone does not extend a turn. |
| Shell and approval completion notices | Deliver a receipt or decision. Automatic resumption has its own eligibility checks. The [continuation window](approval-identity.md) defaults to 30 minutes for a yielded turn. |
| `kj transport attach` with `--wakeup` | Run tick rc on the beat grid. Banto probes without inference and backs off. |
| `kj wait` | Observe a turn, ask, operation or job. A timeout leaves the work running. |

- [ ] Test banto waking the daily Astra context through authorized drive
  and durable evidence. Verify the human console stays idle.
  Exercise a busy final inference, an ask settling twice, interruption, signoff, refusal,
  quiescence, rotation and restart. A rejected or busy admission must leave
  due work observable. Reconcile before retrying. Respect holds.
- [x] Exercise the [tick](../assets/defaults/rc/banto/tick/S10-watch.kai)
  on a disposable kernel. A replacement ask and a new reply on one topic
  each woke banto after the urgent floor, inside the previous backoff.
  The comparison uses sorted ask IDs and topic IDs, post times and counts.
  Two ticks under a refusal hold left the ask pending until release.
  Two quiet ticks past the sweep interval with idle sweeps disabled left
  all turn and token counters at zero. Keep live watches off pending the
  authority review and the admission checks above.

### 8. Decide what an objective needs

An objective means the outcome Amy asked for. Today the senpai carries it in
conversation, [boards](board.md) and handoffs. There is no dedicated objective
record with automatic scheduling. First try one character-owned topic per
explicitly supervised outcome. Keep the brief, authority, owner, evidence,
receipt, last observation, next due check and stopping condition together.
A topic by itself never starts a turn. Banto's own posts are excluded by its
current board probe.

- [ ] Run a real assignment through rotation and restart. Distinguish progress,
  a verified wait on a live handle and repeated lack of progress. Prefer
  completion notices. Reconcile missed events on the existing tick. Never
  relaunch a job just because observation timed out.
- [ ] If due checks or cancellation need atomic state, add only the missing
  structured fields linked to the topic. Recheck owner, authorization, current
  revision, pause, cancellation and budget at admission. Keep human deadlines
  and spending limits independent of model time reminders. Show evidence,
  blockers, pause, resume and cancellation in both clients. Test a late
  completion after cancellation and concurrent supervisors.
- [ ] Compare with Codex [persistent instructions](https://github.com/openai/codex/blob/ef5c0178b7/codex-rs/prompts/templates/persistent_mode.md)
  and [goal continuation](https://github.com/openai/codex/blob/ef5c0178b7/codex-rs/ext/goal/templates/goals/continuation.md).
  The observed 24-hour horizon can renew after 12 hours. Keep that separate
  from authority to spend or extend an assignment.

### 9. Revisit tool delivery only after measurement

Keep [tool discovery and loading](tools.md). Search finds bound tools,
loading selects definitions for inference, and kaish can call bound tools
directly. Codex's Responses Lite changes how definitions reach the model.
Code mode changes how it composes calls.

- [ ] Use 300+ synthetic MCP tools to measure top-five recall, collisions,
  initial prompt size, cache reuse after loading and successful execution.
  Check unavailable tools stay unavailable. Avoid importing workplace schemas.
- [ ] Follow the S5 probe in the tools plan if cache churn or compatibility
  warrants it. Check `additional_tools` with HTTP, WebSocket replay and
  changing loadouts. Consider reranking only for demonstrated recall gaps.
  Compare kaish composition with code mode only if tasks expose a shortfall.

### 10. Remember decisions across rotations

- [ ] Reconstruct a decision from three rotations ago. Follow citations
  to the original blocks. Compare a running log of short observations and
  a compact rotation brief with searching predecessor contexts directly.
  Start with the existing character log (`kj handoff note` and
  `kj handoff tail --window N`). Keep the prompt cost bounded.
- [ ] Design automatic indexing and backfill. Show coverage, age and gaps
  when the embedding backend is unreachable. Catch up after restart.
  Test edits, exclusions, archives and private history. Keep exact search
  usable offline. Both `kj search --all` and `kj synth all` currently
  enumerate active contexts. Neither proves coverage of rotation history.

### Kaibo notes for the first week

Compare review scope and useful findings per call. Record cached and
uncached input separately from output and reasoning. Attach the smallest
complete contract and its tests for focused changes. A single-script
timer review found a genuine minimum-delay bug. The broader guardian
review followed the result across the broker and RPC, and spotted two
misleading wrappers. Use a second independent review for migration,
identity and recovery. Test reported defects against the real interface.

Investigate an explicit exploration budget. A suggested limit in the
question alone did not bound the number of shell calls. Keep host history
and credentials out of attachments.


A review by Claude Fable 5.1 caught conflicting instructions on quiet
turns and stale routing to the monitor for administration. Check the wake
semantics against the receiver's rc hooks and the kernel. A kohai calling
`done` and an ordinary drift have different effects. Compare the prompt
that each worker actually reads with the guardian's evidence. Check backend
availability before scheduling a batch.
