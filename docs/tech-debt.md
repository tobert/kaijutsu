# Tech debt catalog

A scan of the whole workspace at `166c4520e` (2026-12-25), and the goal that
works through it. Delete an entry when it ships. When the goal is done, move
what is left to [`issues.md`](issues.md) and delete this file.

Eleven read-only scanners each took one area. Their reports hold the evidence,
exact lines, fixes and "not covered" lists for every id below. They are outside
the repository, in `~/exomemory/kaijutsu/debt-scan-2026-12-25/<LANE>.md`.

**Evidence.** ✔ means the coordinator re-read the code or re-ran the count and
agrees. Everything else is one scanner's reading: confirm it before acting.
Line counts are estimates unless a command produced them.

## What the scan found

- **The code is in better shape than its size suggests.** Of about 750,000
  lines, a name census found about 50 unused items and 190 used only by tests,
  and exact copies of functions account for about 650 lines.
- **The worst debt is copies that drifted.** One provider, client or verb got a
  fix and its copies did not. Most of the bugs below come from this.
- **Comments are not too many; they are wrong.** About 1.4% of 94,000 comment
  lines carry history words. But about 550 references name about 70 `docs/`
  files that do not exist (a few are fixtures or other projects' paths). ✔
- **Tests are many and mostly honest.** There are about 13,000. The weak groups
  are absence checks that only sleep, tests of a copy written inside the test,
  and per-file fixtures. Test bodies were sampled, not audited.
- **Known removable:** about 11,000 lines of migrations and their tests (D1),
  and about 12,000 lines across everything else.

## Decisions

Amy answered these on 2026-12-25.

| # | Decision |
|---|---|
| D1 | **Schema floor: yes, with a check.** Delete the migration ladder and its tests (DB-1, about 11,000 lines; `migrate*` alone is 8,456 ✔). A database below the floor is refused, and the error names the last commit that can migrate it. One live database has to survive; other installs start fresh. In one stop, the last build with the ladder opens a backed-up database once, the read-only check runs, and the floor build starts only if it passes. |
| D2 | **Wire break: yes, all of it.** Retire 20 kernel methods with no caller ✔, the inert MCP resource and elicitation chains, dead structs, retired stubs and the VFS activity feed, in one `WIRE_VERSION` bump (SRV-1, 2, 5; CLI-2, 3). Every client, Android included, is rebuilt together. Amy chooses when to deploy. |
| D3 | **Delete the `builtin.hooks` MCP server** (B1). `kj hook` is the one way in. |
| D4 | **Retire `execute` and `KernelOutput`** with D2, after their tests are ported to `shellExecute` (SRV-3). |
| D5 | **Keep `kaijutsu-mcp` local mode.** CLI-6 is closed; its false module comment is still fixed. |
| D6 | **Delete the Claude client's DeepSeek dialect** (LLM-3). No backend can select it ✔. |
| D7 | **FSN is not coming back.** Delete `kaijutsu-viz` `fsn` and `scales` (UI-1, 2,005 lines ✔) and the VFS activity feed (with D2). |
| D8 | **The kernel is right about full forks.** Keep the hydration window for a full fork that is attached to a track. Correct the comment and message in `rc/musician/fork/S40-hydrate.kai` (KJB-1). |
| D9 | **The track's tempo applies when a phrase has no `Q:`.** An explicit `Q:` still wins (AUD-2). |
| D10 | **Drop** the aliases `self`, `done`, `sw`, `q`, `grant`, `deny` and `clear`, the no-op `ledger --compact`, and `--system-prompt` with its column. Keep `ls` and `rm` (KJA-8, KJA-11, KJB-13). |
| D11 | **Store track tempo in finer units** and convert existing rows (B12). |
| D12 | **Personal material leaves the repository** (DOC-6). Move `contrib/council` to `~/exomemory/kaijutsu/`, and make home paths, user names and private hosts generic elsewhere. |
| D14 | **Old one-time conversions go with the floor.** Delete `migrate-keyring` (SRV-11), `blocks repair-order` and the retired rc lists (RUN-12). The last build with the ladder does their final run in the same stop. An old `auth.db` is still refused with a clear message. The refusals point to a short manual recipe in `operating.md` and to the tag `last-migrations`, enough for an agent to convert a copy by hand. |
| D13 | **Landing and models.** Merge to local `main` after each wave, then push `main` when the suite and reviews pass (Amy, during wave 1). Never deploy. Sonnet for bounded work, Haiku for sweeps, at most four lanes. DeepSeek through Kaibo reviews each wave; Opus reviews authority and wire changes. |

**Do not touch** without a separate word from Amy: the TUI console (UI-5; last
changed the day of the scan), the performance and rehearsal modules (MCPV-11,
landed the day before), `kaijutsu-launcher`, `kaijutsu-kaishd`, the
`contexts.senpai_ctx` column (DB-11), push-based MIDI capture (AUD-10), and
the ignored `audio keep` authority test (AUD-7).

## A. Bugs found on the way

B1 to B16 and the "nothing there" group are fixed (wave 1). Found while fixing
them, and still open:

- `glob` with a literal prefix (`ro/*.txt`) finds nothing: the prefix is applied
  to the root and matched again by the walker (`mcp/servers/file.rs`).
- `kj audio render` spaces cells by the current tempo, while each cell's stored
  MIDI keeps the tempo it was written at.
- `abc/performance.rs` counts notes itself and skips nested tuplets and the
  graces inside them, which the MIDI writer now plays. Its limits under-count.
- A transient error event or the idle timeout can still resend a step whose
  hosted search had started. A plain early close no longer does.
- A full context reported inside a stream still reads as an invalid request.
- `kj preset remove` and `kj workspace remove` show the confirm latch before
  they check the capability.
- `beat.rs` drops a read error when it restores autostart tracks; `gate check`
  drops one when it reads a guardian's model; `parse_block_metadata` reads a
  corrupt `stderr` as absent.
- `console_assist::assist_hold` returns the same error for "held" and "could not
  read".
- The TUI's `transcript_plan` clones every block, body included, once per frame.

## B. Dead code

| Item | Lines | Source |
|---|---|---|
| `kaijutsu-viz` `fsn`, `scales`, and `voronator` (D7) | 2,000 | UI-1 ✔ |
| 41 unread app theme fields (43 less the two the TUI reads) | 250 | UI-2 |
| Unreachable border modes in `block_fx.wesl`, two components never inserted | 250 | UI-3 |
| `to_abc` and unused ABC and PCM helpers | 350 | AUD-13 |
| Never-called store and database methods; `CasAddress` and staging API | 400 | DB-6, DB-7 |
| `image/` backends; `ResponseBlock` and `llm::Usage` | 225 | RUN-3, LLM-4 |
| `kj/parse.rs` named-argument helpers, most of `plan_clauses`, an empty fork hook | 200 | KJA-15, KJB-5, KJB-6 |
| Unconstructed broker and block-tool errors | 100 | MCPV-10 |
| `ensure_not_self_approval`: a second copy of the check that `decide` makes, reached only by its tests, with a comment that calls it necessary ✔ | 50 | census |
| Unused dependencies: about 20 candidates; six spot-checked by name ✔ | | DOC-8, RUN-4 |
| `assets/test/` (1.3 MB) and unreferenced one-off scripts | 600 | DOC-5 |

Start from `DEAD.txt` and `TESTONLY.txt` beside the lane reports. They come from
a name search, so the compiler has the last word.

## C. Duplication and structure

| Item | Effect | Source |
|---|---|---|
| One `parse_verb` helper for 57 copies of the `kj` parse, help and error preamble | −800 | KJA-2, KJB-2 |
| `kaijutsu-wire`: one codegen and one set of conversions for client and server. The round-trip test now checks the decoder against a copy of the encoder. | −900 | CLI-4 |
| `actor.rs`: one boxed call variant for 67 hand-written forwards | −800 | CLI-5 |
| `BlockSnapshot` constructors call the builder | −450 | CLI-9 |
| `run_llm_stream` (1,416 lines, 23 arguments): a params struct, then one extraction per commit | shape | RUN-1, RUN-6 |
| One hydrate path for boot and lazy load | −150 | DB-2 |
| Verdict mapping written seven times in the broker | −220 | MCPV-6 |
| `fork_full` and `fork_compact` share a commit tail | −120 | KJB-1 |
| Two one-shot model calls with accounting; two summarizer spawners | −150 | KJA-3, RUN-7 |
| Read-only VFS backends; hook admin (D3 removes one copy); text and age formatting | −400 | MCPV-12, MCPV-5, UI-7 |

**Files to split, moves only:** `mcp/broker.rs` (13,154 lines, 8,400 of them
tests), `server/rpc.rs` (10,736), `block_store.rs` (10,049, half tests),
`kj/context.rs` (8,578, 5,350 tests), `llm/mod.rs`, `council/gate_e2e.rs`,
`rc/tests.rs`, `kj/gate_policy.rs`. Moving test modules out comes first: it is
safe and removes most of the bulk. Rename `blocks/block_store.rs` to
`blocks/document.rs` in the same step (DB-4).

## D. Tests

- **Cannot fail, or test themselves:** `kaijutsu-types` DAG tests that walk with
  a function defined in the test (CLI-7, about 700 lines); sparkline goldens for
  a test-only renderer, and shader formulas retyped in Rust (UI-4); "removed verb
  stays removed" (KJB-10); clap aliases (KJA-9); constants and getters (LLM-12,
  RUN-14, DB-7, AUD-15).
- **Claim more than they check:** three "concurrent" block-store tests whose
  tasks never overlap ✔; one passes with every append lost (DB-3). Ten ABC
  fixtures check only the MIDI header and a length (AUD-15).
- **Sleep, then assert nothing happened:** gate (one waits 8 s), console assist,
  refusal asks, summarizer, broker, drift, beat (SRV-10, RUN-10, MCPV-15,
  KJA-10). These pass when the machine is slow. Wait on a later observable event.
- **Missing:** capability refusal on `policy set`, `preset`, `workspace`,
  `embedding set` and `stage commit` (KJB-7); kaishd probe timeouts and stale
  replies (RUN-15); opening a real old schema (DB-12).
- **Repeated setup:** 58 copies of `s`/`argv`, 112 `CharacterRow` literals, 89
  wrapper pairs in `authority_tests`, seven `wait_for` loops, council mock
  servers (KJA-4, KJB-12, SRV-9, LLM-7). About 1,500 lines.

## E. Comments and docs

- Dangling `docs/` references (above), plus 97 `D-NN` citations into a design
  document that is gone (MCPV-8). Fix published text first: MIDI device profiles
  and rc scripts are read by models.
- Comments that state false things: listed in KJA-6, MCPV-8, DB-5, LLM-11,
  CLI-14, SRV-12, UI-3 and RUN-2.
- The supervisor/actor rename left `--senpai` in comments, "senpai" in three
  user-facing ledger strings, and "a actor" (KJB-3).
- README, `contexts.md`, `rc.md` and others name tables, versions and views that
  do not exist (DOC-3). Several `issues.md` entries have shipped (DOC-4).
- Narration with dates, slices and reviewer names: trim where a lane is already
  working. It is not worth a sweep of its own, except `kaijutsu.capnp`.

## Looks like debt, is not

`boxed`, `try_parse_cached` and `warm_command` (stack depth, with a sensor);
the shadow block-row columns; broker subscription compensation;
`external.rs` legacy initialize (third-party protocol); `retire_tests.rs` (a live
verb); `retiredNN` stubs between flag days; refusal-text assertions; tests that
pin Rust constants to shader numbers; ignored hardware tests; `kaijutsu-audio`
beside `kaijutsu-audio-runtime`. Each lane report has its own list. Read it
before editing in that area.

---

## Progress

- **Wave 0: done.** Six tests failed on `main`. One was a stale product string;
  the rest no longer matched intended behavior.
- **Wave 1: done.** B1 to B16, the swallowed failures, one stream driver and one
  HTTP error table for three providers (LLM-1, LLM-2), one MIDI voice walker
  (AUD-4), and D3, D9 and D11. DeepSeek reviewed three lanes and Opus the authority
  lane. The reviews found one crash and one lost protection that wave 1 itself had
  introduced; both were fixed before the merge.
- **Wave 2: running.** Lanes `debt-w2-wire` (D2, D4, D7), `debt-w2-floor` (D1, waits
  for the database check) and `debt-w2-dead` (section B, D6, D7, D12). Left for a
  fourth lane: D8, D10, and the hook scripts, which nothing can create since D3.
- The Bevy app was removed upstream during wave 1, so its items are void.
  `kaijutsu-xr` replaced it. Its headset code needs `--features openxr` to build.
- The brief for lanes is `~/src/wt/DEBT-LANE-BRIEF.md`; the suite runner is
  `~/src/wt/debt-suite.py`. More small follow-ups are in `FOLLOWUPS.md` beside the
  lane reports.
- **Held by others (gemini-neon):** XR commands (`kaijutsu-xr`, `kj/xr.rs`); the
  pinned roster slot, which lands before the wire and floor lanes; the REPL tool
  call without a Gemini `thought_signature`; after wave 4, kernel test-binary
  consolidation.

## Goal

> Work through `docs/tech-debt.md` in the order below until every item outside
> "Do not touch" is fixed, deleted, or written back into the catalog with the
> reason it stays. Apply decisions D1–D13 as recorded.

**Done when**

1. The open list in section A is fixed or moved to `issues.md`.
2. Section B is deleted, and the workspace has no `allow(dead_code)` without a
   reason beside it.
3. D2–D12 have landed. D1 has landed, or is complete on its branch and waiting
   for Amy to report the database check.
4. The section C helpers exist and the old copies are gone. No file in the split
   list holds both its production code and its tests.
5. Section D's named tests are deleted, repaired or written. The test sampling
   in wave 4 is done and its result is recorded here.
6. A test fails when a `docs/*.md` reference names a missing file, and it passes.
7. The full workspace suite passes, or each remaining failure is shown to exist
   at the baseline commit and is listed in `issues.md`.

**Order**

| Wave | Work | Why here |
|---|---|---|
| 0, 1 | Done: see Progress. |  |
| 2 | Deletions: section B, tests that cannot fail, D1–D7, D10, D12. D2 is one lane, alone on the wire. | Less to move and rewrite afterwards. |
| 3 | Section C helpers, one lane per crate area. `kaijutsu-wire` after D2; `actor.rs` after `kaijutsu-wire`. | Needs the deletions done. |
| 4 | Weak and missing tests. Then sample test strength: in the gate, ledger, binding, block store, hydration and beat code, break 10 behaviors each by hand and record which breaks no test notices. | The scan did not measure this. |
| 5 | File splits, one file at a time, nothing else in the commit. Then `run_llm_stream`. | Conflicts with every other lane. |
| 6 | Comments, doc references and the reference test, `issues.md`, README. | Touches every file, so it goes last. |

**How to work**

- Each lane has its own worktree under `~/src/wt/debt-<lane>`, a named list of
  files it owns, and its lane report. At most four lanes build at once. Seed a new
  worktree with `cp -a --reflink=always <built worktree>/target .`; a full build
  is about 75 GB, and the copy shares it. Remove a lane's worktree when it has
  merged.
- Bounded work goes to Sonnet, mechanical sweeps to Haiku. The coordinator reads
  every diff, breaks at least one new test by hand to see it fail, and merges.
- Mock providers only. Do not contact a live provider, the live kernel, audio
  hardware or a live database.
- Merge to local `main` after each wave, when the full suite passes and the
  review in D13 has been answered. Push `main` then; do not deploy. The authority fixes
  are on `main` before this file is committed, because the repository is public.
- Deletions, moves and behavior changes go in separate commits.
- Expect other players on `main`. Merge from it before each wave, and drop an
  item someone else is changing.
- After each merge, check that entries deleted from `issues.md` and this file
  stayed deleted.

**Stop and ask Amy** when a fix would change what a person or model is permitted
to do, alter stored data outside D1, D10 and D11, change the wire outside D2, or
when a "bug" turns out to be intended. Skip that item and continue with others.
