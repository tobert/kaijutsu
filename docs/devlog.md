# kaijutsu devlog

How kaijutsu and its ideas took shape — an evolving narrative, not a standup
log. `git log` is canonical for what landed and when; the design docs under
`docs/` hold current designs; `docs/issues.md` holds unbuilt work. This file
keeps the story: arcs, decisions, and enduring lessons. It reads oldest to
newest.

## Prologue — the first five months (January–May 2026)

Kaijutsu started January 15, 2026, as an agent environment with a Bevy frontend
and an embedded shell (`kaish`). Early development established the SSH and
Cap'n Proto RPC connection layer, Lamport clocks and fork semantics in the block
store, and an MCP broker routing all tools in-process. Demolitions defined the
toolchain: the Rhai scripting engine went once kaish carried scripting alone, and
rig-core was dropped for hand-rolled providers to retain direct wire control
for cache breakpoints and CAS memoization.

## The stance arrived mid-flight

The framing ideas crystallized during building. **Instrument, not harness:**
Kaijutsu is played by people and models together; the kernel is the instrument
body supplying turn requirements without playing the turn. **Shared trust:**
All players sit inside one trust boundary running under a single Unix user;
loadouts and capabilities are ergonomic nudges for focus, never security.
**Context vs. conversation:** The durable block log is the context; the
live session shipped to the LLM is the conversation, hydrated at boundary events.
**No first-class agent:** An actor is always a principal; agent-ness emerges from
forks and drifts, later generalized as **characters** with sheets.

## Config: the kernel owned it, then gave it back (June → August 29)

The kernel initially owned `/etc/rc` and `/etc/config` directly to eliminate
silent fallback bugs, but this isolated configuration from git and host tools.
August policy restored files to host directories under a unified mount
registry (`/config/rc`, `/config/kernel`, `/config/client`, `/config/midi`),
reaching them through `LocalBackend`. Git became the choice about a directory,
preserving a single truth source without special-casing config paths.

## The music stack — from one loop to a band on the wire (June 13 → July 3)

The music stack forced real-time constraints: models play to a beat, and turn
text is the score. Tracks outlive players on durable per-track score contexts.
Audio rendering converged on the wire rule: bytes never ride the track; MIDI
and audio samples converge on a mime-keyed wire cue (`RenderCue`) backed by CAS
and pre-fetched out-of-band. The kernel links no audio FFI; headless kernels
make no sound, but scores remain preserved and replayable.

## ABC grows up (May, then June 30)

Auditing against the verbatim ABC v2.1 spec fixed fourteen bugs TDD-first.
A robustness net ensuring parse-midi-abc-parse never panics eliminated drift.
The engraver shares `Key::signature()` with the MIDI converter so musical
notations cannot disagree.

## The app — text, wells, and carousels (June–August)

The vi editor runs as a kernel-owned modal session behind `EditorSessions`; the
Bevy app renders from a kernel-served editor channel without caching the
editor's document. The time well evolved into fixed, hand-curated and
automatic rings on the room floor, making spatial position deliberate.

## Wires and surfaces (June–July)

RPC transport consolidated onto a single channel requesting subsystems by
name. The SFTP adapter serves `kernel.vfs()` directly with generation counters
as coherence primitives. Subprocess execution in containers uses deny-by-default
loadout rules.

## How we work — the ritual and its lessons

Surviving practices: **House review:** independent models read whole files with
no diff to evaluate holistically. **TDD and fail-loud:** tests must fail against
old code; crash over corrupting. **Demolition:** parity first, then delete
legacy code whole rather than maintaining transitional shims. **Living docs:**
chronology stays in git and devlog; design docs state the present.

## The instrument gets kinder to its players (July 4)

CLI sweeps refined `kj` verbs for agent ergonomics. `kj fork` learned JSON
arguments, datetime seeds provide daily context blocks, and `kj block cat
--latest` retrieves turn artifacts in one call.

## The kernel gets an interior (July 7–10)

Navigation grew a spatial grammar (Up/Down for detail levels, Left/Right for
siblings, Esc to walk up). Wall screens replaced separate dive views: with
fullscreen as a camera pose and zoom inside one Room state, dedicated UI states
dissolved, deleting entire bug classes.

## The app learns to mean its colors (July 12)

UI and 3D scene rendering unified under a kernel-owned `theme.toml` carrying
sRGB UI and linear-HDR scene palettes. Live A/B testing selected ACES
tonemapping, eliminating muted retro palettes.

## The index learns to keep itself honest (July 12)

The semantic index gained safe slot eviction where slots are never renumbered
or reused. Embedding inference moved out of the kernel to lfm2d with explicit
purpose and normalization parameters.

## The filesystem becomes a world, then ambient (July 12–13)

The FSN world was re-scoped from an active file browser to an ambient 3D view
rendering live host activity, using the `MountTable` chokepoint for file heat.

## The filesystem joins the band — /r client shares (July)

Clients share local directories into the kernel via a reverse SFTP channel with
in-band manifests, supported by stateless `open_read_stream` primitives.

## The beat learns to carry its own clock (July 15)

Timing artifacts carry emission wall-clocks; sinks back-date, and stale events
are dropped. The metronome runs scheduled-periodic on deadlines, and the phasor
includes a deadband where it acts as the local clock, achieving sub-millisecond
sync.

## The stolen bridge (August 2–3)

Client connection deduplication fixed multi-process instance collisions.
`kj db backup` added live SQLite backups via `VACUUM INTO`.

## Contexts join a band — SQL-native model config and casts (August 3)

Model config migrated from TOML to normalized SQLite tables edited via
`kj backend|cast|alias`. Casts define who plays; presets store patch args over
verb arguments.

## Errors that were only strings (August 3–4)

Database errors were typed: `create_document` reads database state directly on
conflicts rather than parsing error message strings.

## Tasks join the block model — the household-agent arc (August 4)

Tasks landed as first-class blocks using LWW registers, allowing household
agents to coordinate task state through the block log without schema surgery.

## The day toad played kaijutsu (August 5)

`kaijutsu-acp` bridged ACP clients. FlowBus broadcast rings gained per-subscription
bounded queues: systems must be lossless or terminated, never silently lossy.

## The instrument changes its strings (August 12)

Bevy 0.19 migration validated dependencies by inspecting manifest files rather
than version numbers.

## The denial that pointed at a locked door (August 12)

Gate refusals distinguish diagnosis from action: read verbs remain uninhibited
so players can inspect why an action was denied.

## The mirror that stopped being a mirror (August 13)

`kaijutsu-mcp` shed its CRDT replica stack. Polling became the guarantee; events
became hints. Hook consolidation replaced custom shell wrappers.

## The instrument could not say who was in the room (August 15)

Roster freshness relies on recent activity stamps. Roots form a forest of
directed contexts, preserving immutable lineage.

## The melt begins, and finds two armed fields (August 15)

Dormant wire fields no client read were audited and removed; dead fields are
armed traps awaiting migration.

## The day the wire stopped being a storage engine (August 15–16)

Client-side sync protocols and text CRDTs were removed in favor of an ordered
per-context change feed (`docs/contexts.md`). Document content became plain
`String` with amortized `push_str` appends.

## Two doorbells, one ledger (August 18)

Hook approval prompts unified with the approval ledger. Gate outcomes explicitly
distinguish refusals from absent controls.

## The conversation stops being a widget tree (August 16–18)

Conversations moved from Bevy UI flex columns to cached shaped glyph runs
drawn in a ±1-screen window with scroll as a uniform.

The November app pass found that dock images still contributed their previous
render-target width to intrinsic layout. After a resize, a 1895px window
kept a 2347px UI root, so conversation text wrapped offscreen. Stretch image
sizing removes that feedback. A regression drives the real root and docks
through shrinking viewports at 1× and 2× scale. Conversation chrome now uses
heroic's violet ground, magenta accents, and cyan focus with thinner borders.
An isolated app confirmed widths 2347 → 1895 → 1280 → 800 over BRP;
screenshots showed prose reflow and both border edges inside the pane.
Comparing the whole serialized theme exposed stale fallback values for dim
text, glow, and MSDF gamma. Defaults now agree with the shipped theme, and
the complete comparison replaces the old spot checks.
Long unbroken tokens now use emergency word wrapping in all three text
shaping paths, preserving glyphs within the conversation column.
Theme reload also updates existing pane and dock borders without a focus
change. Compose borders follow the loaded accent instead of a fixed color.
The outermost tiling split now uses the same subtree renderer as nested
splits. Dropping that node had discarded its direction and stacked row
splits vertically. Layout tests cover both directions and nested rebuilds.
UI camera backgrounds follow theme reloads and screen returns; scene
backgrounds stay owned by Room and Heroic while those screens are active.
All 1413 app tests and nine theme-data tests passed. An isolated app verified
long-token wrapping at 800px, border and camera reloads through the kernel's
theme file, and side-by-side plus nested splits through input actions.

Completed tool calls had overridden configured border opacity with 85%, and
successful results had reused the call color instead of the result color.
Both now honor their theme values; paired geometry and error emphasis stay
intact. Two regressions failed before the fix, and all 1415 app tests pass.
An isolated 1280×720 app check confirmed separate call and result colors,
paired borders, and retained error emphasis.
The conversation design pass explores quieter receipts and a separate scene
with dialogue, an artifact workbench, and event history. Those layouts remain
proposals; the shipped change restores the existing palette controls.

Amy's all-day reading check moved the UI to quiet synthwave: plum-charcoal
grounds, lavender-gray text, muted violet tool borders, and no text or border
glow. Heroic retains its scene palette. Successful tool output now follows
the loaded foreground instead of hardcoded teal; captions retain readable
opacity independently of the stroke. The behavior tests failed before the
fix; all 1416 app tests and nine theme-data tests passed. A 1280×720 isolated
app confirmed the palette on prose, tool calls, results, and inline notation.

Tool frames became horizontal rules with inline captions. Exclusion now has
an explicit caption and a static striped gutter; ordinary rows no longer
carry an ambiguous `x`. Error attention lasts at most three seconds, then
failed tool accents settle at 65% of their configured opacity. Severe errors
keep their strength, focus stays steady, and diagnostic text stays readable.
Timing uses recorded creation or update stamps, so unchanged historical
errors do not replay attention. A later edit to a failed receipt can briefly
make it recent again. Waiting-state animation remains separate work.
All 1422 app tests passed. An isolated app verified exclusion through the
kernel, a real failed builtin, and stable pixels after attention settled.

The next reading pass gives model prose its own watery-blue `assistant_fg`
and restores the slow OKLCH rainbow for plain user text. Rich content and
receipts stay steady. The rainbow uses a style-table entry and existing GPU
time, so animation does not reshape text. Tool calls gain caption clearance
and a separate command glyph; successful results keep status without another
rule. Violet call accents regain contrast without restoring glow. Waiting
receipts use amber even when their transport envelope carries an error flag;
they do not replay error attention. Empty waiting receipts retain their caption.
The desktop check exposed an older receipt stored as an error while its ask
remained open. Waiting presentation therefore joins the live ledger by tool
call ID before formatting, rather than relying only on the stored status.
Closing an ask refreshes the transcript and Neo even without a block edit;
the underlying receipt remains unchanged. Failure counts and error navigation
use the same pending-ask association. All 1446 app tests pass, including a
ledger-only dock refresh test. The runner rebuilt and restarted successfully.
An isolated app confirmed user color motion while model and tool pixels stayed
identical across frames. The integrated suite passes 1441 app tests, nine
theme-data tests, and 94 presentation tests.

Neo opens with `Ctrl+A e` beside the existing conversation. The first workspace
indexes recent typed artifacts and events without duplicating the transcript.
Selection follows source block IDs, and `Shift+Enter` reveals the exact source.
The panels move below the transcript in narrow windows; leaving Neo restores
the transcript width. Context switches clear selection. Approval waits remain
amber in history. The history is still while idle.

The integrated tests cover source reveal, selection across updates, context
switches, and viewer round trips. The TUI still builds with the shared action
variants. A running isolated app verified keyboard selection and source reveal,
plus 1280px side panels and a 640px layout below the transcript.

The Workbench now reads a diff by source block ID with its own row budget.
It shares the transcript's diff parser and theme colors. Editing the source
refreshes the preview even when its title stays the same. Each panel keeps
its selection across transcript scrolls and unrelated events. History uses
the call ID to name a shell result and to find the artifact when switching
panels. The number of intervening History events describes document order.
An ordinary `diff -u` result exposed a gap in the explicitly typed fixture.
The Workbench and full viewer now recognize parsed patches in plain output.
A trailing exit marker stays in the source. A `diff_block` receipt points at
the separate artifact it created. For typed `kj diff` results the transcript
reads the patch body while the structured sideband carries provenance.
The first perspective scene encoded calls and results as bars. Amy found the
diff and event text more informative. Conversation now has an expandable
text rail, and Neo uses perspective for the documents themselves. Selecting
an event brings its linked patch forward while the dialogue stays anchored
to the reader. The two layouts share the block index and selection.

Neo gives each visible turn a shallow fold and runs a thread through the
selected call, its receipt, and its patch. The notch uses the call's place
in the block log even when another turn arrived before the receipt. An
isolated MCP kohai exposed both forms of shell output. A result can hold
the patch itself, or a single `diff_block` command can return the ID of a
separate patch. Following those IDs keeps independently authored patches
distinct even when their text matches.

Neo shares Heroic's dusk sky and floor colors. Smoked sheets cover the
grid behind each passage, patch, and receipt. Exposed filenames identify
the sheets farther back, and four short corners mark the stack the player
can browse.

Neo Boards has its own screen. It reads recent board activity across contexts
while the rehearsal continues, and the controller follows the same three
levels as the keyboard. A visit to Chomosuke’s notes saves the reader’s place.
The guide uses posts the character has already published.

Conversation opens with Workbench and Event History beside the transcript
on wide windows and below it on narrow or short ones. The tiles share
one-pixel dividers. A highlighted heading identifies the panel the reader
can browse. Event History uses the same selected-event details as Neo.
A patch and its creation receipt can be separate blocks. Looking up the
returned block ID in both directions lets a reader browse from the patch
to the result and back while keeping their transcript position.

Mounted kaish writes can also populate Workbench during a shell call.
The kernel captures the previous text at file replacement and groups edits
by command and path. It publishes a typed diff through the context change
feed and updates the same block on later writes. The parent command gives
the reader a source before its result arrives. A trace block keeps that
preview out of the model's conversation history.

Formatting an error can add `error ←` ahead of its text. Applying the original
ANSI color ranges to that heading reproduced a viewer panic inside the arrow.
Conversation now keeps those ranges only when the displayed text preserves
the corresponding source bytes, including when a trailing newline is trimmed.

## The file cache learns what vim already knew (August 18–20)

Disk is the source of truth; file buffers operate like vim swaps. Dirty buffers
write durable rows, and `:w` refuses overwriting changed disk generations
without explicit overrides.

The mounted shell backend now traces successful file operations with the
identity captured when its shell was built. That places observation after
the write-through flush and preserves attribution for background work.
External programs can open host files independently. Tracking those changes
across a workspace remains open.

## The scripts that shipped and never arrived (August 20)

rc seeding checks installation status visibly; uninstalled scripts report an
explicit missing state rather than failing silently.

## The turn that said it had finished (August 22)

A turn-in-flight registry tracks active inference runs, avoiding race conditions
between stream completion and next-block submission.

## The seat you ssh into (August 30 → September 8)

The TUI client landed as a standalone ratatui binary communicating over ACP,
providing terminal-native interaction with vim bindings.

## The answer that travelled as an error (September 1–2)

RPC protocol errors distinguish transport faults from logical semantic refusals.
Approval execution triggers automatically upon ledger authorization.

## The name that had no home (September 5–8)

Characters acquired sheets and keyrings. Handoff notes live in ordinary
performer-attributed blocks, replacing ephemeral signoff files.

## The hardware gets its own body (September 7–8)

`audiod` daemon manages real-time audio hardware independently of the GUI app.
Nodes track clock offsets relative to the kernel timebase to tolerate network
skew.

## The file that answered a question the code already knew (September 9)

CLI verbs declare their side effects (`Effect::Read | Write | Destroy`) via
exhaustive pattern matches on parsed enums, replacing error-prone sidecar lists.

## Context types choose their prompts (September 10)

Prompts separated into character-specific rc files rather than forced
universal bases.

## The kernel that fsynced every word (September 11)

SQLite WAL mode configuration switched from FULL to NORMAL durability,
eliminating redundant fsync storms and reducing write overhead.

## The approval that resumed its coder (September 12)

Ledger approvals automatically wake and resume waiting agent turns.
Invocations track requester, performer, and reviewer identities.

## The message that knew where the player was looking (September 13)

Async messages submitted during active turns anchor to conversation edges,
ensuring models receive inputs in correct conversational context.

## The tui takes the alternate screen (2026-09-13)

The TUI adopted the terminal alternate screen for reliable buffer rendering and
clean scrollback handling.

## Retiring duplicated state (September 16)

A major architectural cleanup removed legacy adapter mounts, duplicate client/server
state caches, and redundant synchronization code. Mutation acceptance unified
under single-owner transactions across all wire surfaces, establishing strict
atomicity between journal commits and prompt projections.

## The kernel with no one to answer to (September 16)

`kaijutsu-server init` provisions root characters and keys before startup,
eliminating bootstrap anonymous states.

## The benchmark that measured the harness (September 18)

Harbor meta-harness integration and `kaijutsu-solo-acp` enabled automated agent
evaluation against standard benchmarks (Terminal-Bench) to monitor token costs
and behavior under constraint.

## Burning down the well-defined half (September 20)

Parallel subagent passes burned down accumulated backlog issues, tightening
invariants and removing deprecated code paths.

## The morning rotation (September 21)

Context rotation received a dedicated UI shortcut (`Ctrl+A r`), archiving old
seats and spinning up clean successors from handoff notes.

## The session that answered for its neighbor (September 25)

Session ID isolation (`CLAUDE_CODE_SESSION_ID`) prevented concurrent agent
instances from cross-updating or archiving each other's transcripts.

## Kaijutsu stops trusting the whole host (October 2)

Host file walks exclude sensitive paths (`/proc`, `/sys`), and memory caps
prevent unbounded recursion during glob searches.

## Council guidance becomes chat (October 6)

Council contexts evolved into persistent chat sessions, allowing character
guidance to update dynamically through conversation.

## The ledger stops borrowing a context (October 8)

Ledger RPC methods became context-free, allowing clients to query and manage
approvals without attaching to specific conversation documents.

## Reading the bumps back (October 10)

Council interaction history records reversibility metrics, allowing automated
escalation when agents stall repeatedly.

## The app catches up (October 11)

The Bevy app migrated to Bevy 0.20, integrating WESL shaders and updating its
compose outbox to match tui editing parity.

## The nudge that read as the user (October 16)

Kernel notices and completion events deliver via structured system messages
rather than disguised user turns, preventing model confusion.

## The server that kept no records (October 17)

Council backend integration (gogi) shifted to stateless request payloads,
removing server-side context mirroring.

## The root takes a seat (October 25)

Root console sessions gained model support alongside dedicated non-model
shell child contexts accessible via Ctrl-Z.

## Bootstrap, and the review comes due (October 27)

`kaijutsu-server bootstrap` streamlined initial offline provisioning, supported by
rigorous architectural audit cherry-picks.

## A drift into ROOT waits for the human (October 28)

Incoming drifts into root contexts route through the approval ledger as
`Pending` asks, requiring explicit human release.

## A context ready to roll (November 1–5)

Context types melted into characters. Every context gained a strict senpai edge
and inheritance rules, simplifying authorization and lifecycle management.

## Carrying the conversation without the bulk (November 5)

`kj fork --drop` and conversation stubs compact large historical logs into
summaries, preserving execution facts while reducing token overhead.

## A context learns what changed while it waited (November 8)

File watchers allow contexts to track host file modifications asynchronously,
injecting updates as system blocks before the next prompt.

## The council server becomes a backend like any other (November 8)

`kaijutsu-council` consolidated chat turns, embeddings, and gate decisions under
one unified contract (gogi).

## The pane that held a third of the screen (November 10)

Reasoning and long tool outputs fold into collapsible summary lines in both UI
and TUI, keeping conversation flow readable.

## Signing in to a ChatGPT plan (November 18)

OpenAI's "Sign in with ChatGPT" plan usage lets an open-source app call the
Responses API on a Plus or Pro subscriber's plan, so the `codex-app` bridge,
which existed to reach the plan through Codex, was deleted along with its
inline tool seam. A `chatgpt` backend is a preset over the OpenAI client that
speaks `/v1/responses` under the plan's narrower contract. Sign-in is
paste-back rather than a loopback listener, so a kernel on another host needs
no tunnel. Grants are kernel state, not config: they live in a 0700
`credentials/` directory, not the 0644 `kernel.db`, and rotating refresh tokens
are written before use under a per-backend lock. Kaibo's #253 was the
template.

Plan prompt caching warms slowly over HTTP, and a probe showed that a
Responses WebSocket under `store: false` continues a response on the same
connection and hits the cache at once. So a `chatgpt` request inside a turn
now goes on its context's WebSocket, and sends `previous_response_id` with
only the new items when it extends the last exchange there. The comparison
is on a normalized view of the input rather than the rendered JSON, because
the builder drops reasoning from earlier turns and the server sends ids and
annotations the builder never writes. Anything else sends in full, and a
failed upgrade or a lost connection falls back to a full request, so the
rule can be strict without losing a turn. HTTP stays as the fallback and as
the off switch.

## Give the reason with the denial (November 19)

A reviewer's denial reason belongs to the accepted decision. The ledger writes
it on the decision event in the same transaction. The asking model reads it
in the tool result, so a reviewer does not have to send a second block that
may arrive after the turn ends.

## Working directories during a tool turn (November 19)

A removed working directory is a tool error, not an ask. The failed call
runs nothing even if the kernel found a parent to use for the next call.
Model tool batches read the saved directory once so dispatch and file write
ordering agree after a shell `cd`.

## A judge bumps before it asks (November 19)

Model judges use the gate's durable bump history, not an in-memory breaker.
The third would-be bump within 30 minutes asks; the judge keeps judging.
The same policy keys apply to Council v2 when set under `[judge]`.
Existing host council policies still load until the host is migrated.

## The embedding model is a model on a backend (November 19)

`embedding_config` named its backend by text and held the prompt profile
itself, so `kj backend remove` could delete the backend under the semantic
index and the next start turned the index off with a log line. The setting
now points at a `backend_models` row by `(backend_id, model)`, the row holds
the profile, and both removal paths refuse while the index uses them. It
stays one setting for the kernel, not a character slot: every context is
searched in one vector space. `kj embedding set` runs the startup checks
before it writes. The kernel also builds on macOS now: `rustix` 1.x has the
no-replace rename there.
## A model reads its output once (November 19)

A shell result's `[data]` line repeated the output for every `--json` call
and for `seq`, `find`, and `glob`, so the model read a list twice. The line
now comes only when stdout does not already show the data; a `kj` verb whose
table abbreviates still sends its handles. The decision is by content, not
by who produced the data, because the same builtin prints either way. The
`[latch]` line is gone: stderr already names the confirming command.

The preview limit moved from constants to the character's model
(`kj character model set --preview-kib`), copied into a context's `model`
slot like `max_tokens`, so a small model can take less than Codex's 40 KiB.
The shell and its tool description read the same value. It stops at 48 KiB,
below the broker's 64 KiB shell budget, which would otherwise cut the
envelope with no `/v/cas` copy.

## The heroic view and the eight-bar council band (November 21)

The heroic view (`Screen::Heroic`, `Ctrl+A k`) renders every playing track's
anticipation and commitment along a perspective highway driven by wall time.
Its camera is solved from framing ratios rather than fixed world coordinates,
its identity hues share one golden-ratio OKLCH rule with the room and the time
well, and `kaijutsu-present` owns the pure 10-rule `WorkStatus` classification
and covered-phrase slack math. When no track is playing, the highway stays calm
and empty; no client-side fake driver generates synthetic traffic.

The 130 BPM trio attached bass, pads, and drums to one track. Heroic now
gives each attached musician a lane and selects the phrase details by performer.
Conversation lays out a long score across systems at the available column
width. The music tour shows that score with the side panels closed, then
selects the named musicians on the road.

Live testing across `zorak` (TiMidity++ on `ff4sf2.sf2`) and `moltar`
(FluidSynth over PipeWire) turned up four practical lessons:

- `rays::apply_tracks` had been gated to `Screen::Room`, so entering
  `Screen::Heroic` from the conversation view left `WellTracks` and beat
  phasors unpopulated until `apply_tracks` moved ungated and `live.rs` seeded
  `WellBeatsRes` from live `TrackInfo`.
- Real FluidSynth advertises `"FLUID Synth (<pid>)"` with a space in ALSA
  sequencer client names, which `"fluidsynth"` missed until `"fluid synth"`
  joined `SYNTH_PATTERNS`.
- Metronome click config defaulted to `enabled = true` and loaded only at
  connect; defaulting it to `false` and polling `metronome.toml` every five
  seconds lets clients mute or toggle clicks without restarting `audiod`.
- Musician decision programs must match the track's 32-beat phrase (`PHRASE`):
  4-bar programs leave eight seconds of silence per phrase at 120 BPM, whereas
  8-bar programs (`bass-bars.json`, `pad-bars.json`, `drum-bars.json` with
  `shuffle = 2`) play continuously across the 3-track `lfm3-omni` band.

The notation rehearsal found a score could contain an empty ABC block
alongside playable MIDI. The kernel had read the phrase from durable CAS
to derive MIDI, then looked in the timeline's RAM cache a second time for
the text. The score writer now uses the same resolved bytes for both.

In Bevy, one of five staff lines survived fitting an eight-bar phrase to a
930-pixel column. Giving strokes a minimum width of one physical pixel
kept all five visible. The bass chair and its decision program declare
bass clef. Neo includes ABC in its artifact stack and reveals the selected
phrase in Conversation.

The drum chair spells a kick as `C,,` to play GM note 36. The engraver
places that kick in the bottom space, the snare in the second space from
the top, and the hi-hat above the staff with a cross head. A percussion
clef selects this layout. Channel 10 supplies it when the score omits a
clef. Other percussion without a kit position uses the middle line.

The Time Well uses two gestures for the rehearsal. A track’s own clock
moves a packet along its ray. A context finishing a turn sends one ripple
toward its seat. The room floor used to lift every trace to the same peak,
which erased the differences in brightness the theme gave them. Keeping
those differences lets the live signals stand out against the wiring.

The rehearsal score now occupies a wider octagon around the well. Each
flat face holds one measure of the players’ committed ABC. Printed music
normally gives dense passages more space. In the room, every staff uses
the same distance per quarter note so that a kick and a bass entrance at
the same tick meet the same playhead. The app engraves the eight faces
when their music changes and moves the band from the track clock.
The south Switchboard stands on its own. Removing the enclosing panels
also removed the Radiators carousel stop, whose content was the lighting
on the diagonal panels.

## The rotation signoff (November 23)

A rotation asked for from inside a context's own turn used to archive the
predecessor in the middle of that turn. The turn then spent a model call on
tools its archived context refused, and its last words landed after the
successor was live. Interrupting the turn is the other fix, and it throws away
the part worth keeping: the leaving context's own account of what it finished.

So `kj context rotate` now stops before the archive when the context's own turn
holds its conversation lock. It creates the successor, runs `create`, writes
the handoff brief, and registers a `PendingRotation` on that turn; nothing else
moves, so the label, ring seat, and handoff pointer never name a successor that
does not answer yet. The turn takes exactly one more inference. `builtin.turn`'s
`done` is the whole surface of that call — built for it on demand, offered
whether or not the loadout opted into `builtin.turn`, and answered from the
registered server so a loadout's own `done` cannot intercept it. Anything else
the model names is refused with an error result rather than left to fail
against an archived context. The turn ends after that call whether or not the
model calls `done`; nothing schedules it, and no retry or continuation spends a
second signoff call.

The turn's end then settles the rotation: the predecessor's `archive` lifecycle
runs while it is still live, and the same one transaction as an idle rotation
archives it and hands its place to the successor. The `done` verb is admitted
first, so the report still drifts to the senpai — for a signoff report it runs
even in a turn a person prompted, which the ordinary end suppresses. The
settlement holds a reservation in the turn registry until it finishes, so a
second rotation refuses rather than racing a commit, and a turn that ends
holding a rotation it never settled says so in the kernel log.

Idle rotation is unchanged, and so is a rotation aimed at another context. The
trade is that a rotation is no longer atomic with its command: it is atomic at
the turn's end instead, and a kernel that dies between the two leaves the
predecessor live and the successor unlabeled for inspection, as a rotation that
stops before its commit always did.

## Boards — shared topic rooms and exomemory (November 22–23)

Contexts hydrate into LLM conversations and drifts push direct messages into a
context's live mailbox; neither is a pull-based room where multiple players post
working notes, coordinate kohai, or build a curated knowledge base.

Slices 1–3 of `docs/board.md` add **boards**, **topics**, and **posts** directly
on top of `BlockStore` documents (`DocKind::Topic`, no `contexts` row) so they
never hydrate into a conversation and never wake an autonomous turn:

- **Ownership without a global scope:** Characters own named durable boards
  (`banto/memory`, `librarian/kb`). Each context has at most one lazy working
  board (`contexts.board_id`), carried across `kj context rotate` and reachable
  by direct kohai as `.senpai` for team coordination. Kernel-wide exomemory
  belongs to an ordinary `librarian` character rather than a special global
  table.
- **Zulip-shaped flat topics with backrefs:** Posts are numbered `#1`, `#2`, …
  in log order; `kj board reply '<topic>' --to 3` stores post `#3`'s `BlockId`
  in `parent_id` and renders a one-line backref header while keeping topics flat.
- **Curation gradient (`open` → `curated` → `librarian`):** `curated` boards
  hold non-owner posts as `Status::Pending` + `excluded = true` with an
  `Origin::Board` ask in `approval-ledger`, settled via `kj ledger allow|deny`
  and overridable per character/rc in `gate.toml`. `kj board promote --summarize`
  distills a working topic into a curated board with `promoted_from` provenance.
- **Exact board-scoped semantic search:** `kaijutsu-index` skips `excluded`
  blocks in `extract_context_content`, subscribes to `"block.*"` in
  `FlowBusStatusReceiver` so terminal inserts and hide/unhide re-index, and
  exposes `SemanticIndex::search_in` over `KernelDb::list_topic_ids` rather than
  duplicating `board_id` into `index_meta.db`.

Two DeepSeek Kaibo reviews caught a critical legacy-DB migration bug
(`idx_contexts_board` in `SCHEMA` running before the `ALTER TABLE` ladder), a
high-severity `"block.status"` subscription filter that would have dropped board
inserts/excludes before reaching the embedder, a UTF-8 `split_at` panic in
`parse_duration_ms`, reversible ledger denials via `unhide`, and unthrottled
curated-board asks; a 7-mutant audit confirmed 6/7 killed and added direct test
coverage for `BlockStore::set_excluded`'s pending-held guard.

Musicians use their own character board for track notes. Heroic opens a board
reply at the selected performer's playhead, so a note can name the music
heard before its author finished typing. A shared track handoff belongs to
the score context's existing board, reachable by track name. Chomosuke keeps
rolling conversation summaries and ensemble observations on its own character
board. Readers can choose a topic without adding every board post to their
conversation.

In the Nagaya trio, three musicians wake every 64 beats and Chomosuke every
128. The observer reads each playing track's latest score and handoff, then
posts one cue to its vibe. The previous vibe already travels in its prompt,
so a short hydration window leaves room for the new score. During rehearsal,
a handoff naming the chord and rest in ABC reached the chord player and
produced the requested release on beat four of bar 16. The linked MIDI gave
us a way to check Chomosuke's reading of the turnaround.

Chomosuke can hear the opening of the committed mix alongside the score and
handoff. The first LFM3-Omni trial exceeded the audio encoder's input limit.
An eight-second bound on synthesis kept the listening turn small. A second
turn exposed a different limit. Its WAV was in the durable log, but the tick
trace had displaced it from the model's two-block window. Keeping the clip,
prompt, and trace together delivered the replacement WAV on consecutive turns.
The listening observer now wakes every four 64-beat player phrases. Asking it
to copy an explicit handoff in ABC brought the requested rest back into the
chord player’s prompt.

Chomosuke keeps a common observing stance and composes it with either
conversation or score instructions at create. The score reader can send a
separate request to Toolie on the track board. That leaves a playable cue
for the musicians and gives the engineer a durable place to claim work and
report tool results across rotations. The first desk trial sent and restored
a chord pan change. Putting a user caption before the WAV gave each listen
its own turn boundary. Previously the window pulled the preceding score and
vibe into the new request and LFM3 kept repeating the old handoff. The
listener now returns a player cue separately from its desk request. On a
request to inspect the bridge, Toolie also tried to lower bass expression.
The desk refused the change. Inspections now expose only the status tool.
Toolie gains the mixer tools for a turn when it claims an explicit change.
After a later reply mistook a chord pan value for a bass delay, the done rc
began publishing the actual tool receipts. The listener reads their timings
and misses at the start of the desk preview.
The rehearsal bridge now stages MIDI before launching
each due chair on the same playback grid. Moving the outgoing note releases
into the new MIDI at time zero let three successive phrases start together.

When the listener repeatedly paired attacks from different phrases, we
reduced its score window to the newest played tick on each track. Chomosuke
writes one observation tied to the score or clip. Its rc forwards that note
to Toolie, who decides whether to inspect the desk.

In the audio rehearsal, Omni called the native `add_note` tool. Its first
attempt copied a long ABC phrase and exhausted the output budget before
the call closed. Limiting the excerpt to the opening two bars let the next
call complete. Plain LFM3 handles the desk on Spaceghost’s other GPU.
The engineer reads notes addressed to `@Toolie` at its own cadence.

## Shell tool naming

Swapped the two shell tools so `shell` (`builtin.shell`, `facade:shell`) is the
read-write shell and `shell_readonly` (`builtin.shell_readonly`,
`facade:shell_readonly`) is the explicit read-only shell. Each character now
holds a single shell facade, dropping the duplicate read-only shell from
`banto` and `person`. Migration `shell-facade-swap-v1` remaps persisted
bindings and hooks on boot so existing read-only contexts move to
`facade:shell_readonly` rather than widening to writable.

## The MCP surface learns to listen (November 22–27)

Four MCP plan slices merged to `main` on November 22. The kernel's MCP client
gained a Unix-socket transport and `subscriptions/listen`. `kaijutsu-mcp`
gained resource templates and coalesced drift and event subscriptions. Hooks
remain the fallback, and a live subscription suppresses hook drift injection
on its context. Elicitation runs through MRTR on 2026-07-28 clients and
`peer.elicit` on 2025-11-25 clients. Shell tasks use SEP-2663. Antigravity
(`agy`) got a hook adapter.

Service mode (`--listen-unix`, `--listen-http`, `/hook`) was built in the same
slice and deleted on November 27 in `28917e7b`. A shared service would proxy
one kernel connection per agent session, and nothing configured it. Amy's
word was "ewww". Stdio is the one path. The kernel's MCP client keeps its
Unix-socket transport.

On December 5 the kernel's client dropped legacy `resources/subscribe`. It
kept no record of those subscriptions, so a reconnect would have silently lost
them, and two mechanisms meant two failure modes. Subscribing now needs a
2026-07-28 server; older servers still serve tools and reads.

## A session mirror the kernel binds (November 28)

Amy wanted each Claude Code session to feed its context "almost as a
mirror, mostly so we can monitor without seeing the claude code window."
The binding had lived in `kaijutsu-mcp`, keyed by a label: the process
registered a placeholder label at startup, because the session id was a
guess from the newest transcript file, then renamed the context once a hook
named the real session, with a client-side upsert and a suffix race-retry
behind it. The kernel never knew a session existed.

The kernel now owns the binding (`agent_sessions`, `kj session attach`,
`c5b7e83e`), and the bridge binds lazily on the first event that names a
session (`780ec850`). The gate rule that let the bridge's `kj context
create --parent <hub>` through became a rule for the verb it runs now
(`bb99152c`). Amy chose what the mirror keeps: prompts and replies.
Copying thinking is out ("we don't even want to appear to be trying"),
and dropping tool calls "might even be ideal." `/clear` starts a new
context, and subagents get child contexts. The session id for a tool
call comes from Claude Code's own `~/.claude/sessions/<pid>.json`, so
nothing reads a transcript. The rewrite removed about 5,000 lines.

`shellDryRun`, the `PreToolUse` forward to the kernel's dry-run gate, had
already been retired in `a9c9a48b`; a lane brief that asked to keep it was
working from stale notes.
## A turn names its session to the gateway (November 30)

On the Aperture gateway every kaijutsu request appeared as its own session,
while kaibo's runs grouped. Paired probes with unrelated content settled what
Aperture reads: any Anthropic `metadata.user_id` groups, OpenAI chat groups
only by a content fingerprint, and native Gemini never groups, whether by
fingerprint, a `session_id` header, or `labels`. Kaijutsu sent no session id
on any path that reaches the gateway.

A turn's requests now carry its context id where each provider documents an
id: `metadata.user_id` on Anthropic's API, `prompt_cache_key` on hosted
OpenAI, and `labels.kaijutsu_context` on Gemini. Other OpenAI-compatible
servers get no new body field, because they may refuse one and Aperture
fingerprints them anyway. Every HTTP client also sends `x-kaijutsu-context`
and `x-kaijutsu-turn`, which a gateway admin can index to filter logs; the
plan route's WebSocket sends only the context, since its connection outlives
a turn. One-shot prompts carry no trace and stay ungrouped. `llm/session.rs`
holds the one definition, and the plan route's `cache_session` folded into
it. Kaibo's review caught the WebSocket gap and the ungated DeepSeek-dialect
`metadata`.

Amy noticed pi sends `x-session-id`, and a second probe round found Aperture
groups by that header on all three formats, where a per-session `Referer` did
nothing. Every turn request through those clients now sends it too (council
backends speak to their own server and send none), so the feature request we
drafted for Gemini and OpenAI chat grouping was not needed.

On the work gateway, decisions calls to luna then showed up with no session.
The headers rode only on a turn's trace, and the decisions client, the
guardian judge, distillation, image descriptions, and external MCP calls over
HTTP never had one. Each now names the context it serves through
`session::Origin`: the decisions judge and the guardian name the judged
context, `kj gate replay` and `kj backend decide` the caller's, and
distillation and descriptions their context and the turn row they open. An
origin adds only the headers. The provider fields stay turn-only, because they
also key prompt caches and the Responses WebSocket pool, where a judge's
one-shot would replace the turn's idle connection. One streamable-HTTP MCP
connection serves every context, so its configured headers cannot name one;
`mcp/servers/http_origin.rs` wraps rmcp's HTTP client and adds the headers to
each POST whose `_meta` names a context (calls and resource reads), and copies
rmcp's private same-origin redirect policy to do it. MCP calls send no turn,
which `CallContext` does not carry. Kaibo's review and ours both found the
broker's resource-flush re-read under `CallContext::system()`, whose fresh
random context id would have opened a phantom gateway session per flush; a
system call is now made for no context, and its `_meta` names none.

Then the council and the trace. Council backends had sent no session, and
only council decisions carried a `traceparent`; model, decisions, and MCP
requests carried none, so a gateway's spans could not join the kernel's
traces. One function, `session::edge_headers`, now gives every HTTP request
made for a context its session headers and the current span's W3C trace
context. `CouncilClient::with_headers` carries them per call (a clone shares
the connection pool), replacing the client-wide `with_traceparent` and the
`decide_traced` parameter. Council generation takes them before spawning its
call, since the spawned task has no span. MCP calls take theirs from the
`_meta` trace that `build_meta` already writes inside the call's span, because
rmcp sends from its own task. The kernel's tests check propagation with
`kaijutsu_telemetry::test_tracer`, a thread-local OpenTelemetry subscriber that
exports nothing.

The gateway also decouples the API from its hostname. A GPT model behind it
rejected the generic Chat Completions token limit. On December 13 we gave
the existing backend kind two explicit choices. `openai-chat` uses OpenAI's
Chat Completions fields at the configured URL. `openai-responses` shares the
plan client's request builder and stream decoder over HTTP, uses the
backend's own authentication and carries the slot limit as `max_output_tokens`.
The plan keeps its own sign-in and provider-controlled ceiling. On the plan,
Astra 6.3 used a regular shell function, waited for approval, and reused the
result in the next turn. That gave us a baseline before changing tool delivery.

A drift during a shell approval exposed a distinction the Responses request
builder could see only from the kernel. A new user message can arrive
inside the same model turn. The runtime now records the history length at
the first inference and keeps that boundary across tool calls. If a hosted
reply becomes several messages during translation, its boundary moves with
it. A full resend keeps the current turn's encrypted reasoning. A WebSocket
continuation sends just the tool result and the new observation.

## One Invocation, copied whole (December 4)

Getting the turn id onto MCP calls showed why every such change was
expensive. Who asked, who performs, the context, the session, the tool call,
and the trace lived in `ExecContext`, `CallContext`, `KjCaller`, and
`ShellIdentity`, and each hand-off copied them field by field; a field reached
only the layers someone remembered to copy it through (`tool_call` never
crossed into kaish). Now they live in one `Invocation` (`invocation.rs`) that
`CallContext` and `KjCaller` hold as `inv` and every hand-off clones whole.
`ExecContext` was `CallContext` under another name and is gone.

Amy chose explicit `ctx.inv.x` access over `Deref`, and `Option<ContextId>`
over the nil id that meant "made for no context". Readers that need a context
call `require_context()` and fail loudly; listings stay total. The shell is
crossed in one place: `Invocation::shell_vars` writes the per-command facts
into kaish's per-call variables and `Invocation::from_shell` reads them back,
for `kj` and for MCP calls a script makes alike. `KJ_RC_DEPTH` moved into it,
and a context may not export the names it owns, since its durable exports
share the scope the reader looks in.

The second pass was the test of the first: `KJ_TURN` in a turn's shell and
the turn on MCP calls (`_meta` `io.kaijutsu.v1.turn_id`, `x-kaijutsu-turn`)
took about 35 production lines in five files: the field, the crossing, one
line where the turn loop takes its id, the model shell's variables, and the
MCP meta and header. The refactor itself was mostly mechanical: field reads
moved to `.inv.` by a script driven by rustc's E0609 spans, and Haiku lanes on
disjoint files rewrote some 150 test literals and Option reads; the judgment
sites (about 80 production reads of a context that might be absent) were done
by hand.

## Hydration repairs; the live stream refuses (December 6)

A hosted result whose call is not in its reply is handled two ways on
purpose. On the live stream it is a provider protocol break and fails the
turn. In hydration it is curated history: a person may have excluded the
call with `kj stage exclude`, so the result is dropped with a warning, as an
orphaned `tool_result` is, and an unanswered call is left out. A change that
kept the orphan and refused it in pairing validation made one exclude
refuse every later turn; a second that let a later turn's result bind to an
earlier reply's open call wrote a result the next hydration dropped. Both
were reverted. If the provider ever needs an earlier call answered, the
answer belongs in the reply that holds the call.

Parallel lanes that each delete fixed entries from `docs/issues.md` merged
cleanly twice while bringing deleted entries back. After merging lanes,
check every entry line deleted that day against the file.

## One human console (December 13)

Bootstrap used to give the human a privileged shell and open a model
context called console. That split made the obvious name point at the
wrong seat. Fresh kernels give the human both the character name and the
context label `console`. Astra coordinates work separately. Consolidation
keeps the human principal and context ID, archives the former model seat
and moves its live children in one transaction. Keep this operation
separate from deployment so the verifier can compare the same console
before and after a binary change.

A fast interactive turn could finish before the client learned it had
started. An interactive submit may also join an existing turn. Publish
the start once that choice is known, deliver starts and outcomes through
one subscription, and reconcile pushes with listings in the shared client.

A reviewer scored an action below the allow threshold. The caller stopped
but described the bump as a report. Both shell paths now name the outcome
and explain the threshold. A caller can tell whether a human has anything
to answer.

## Initiative leads and peer requests (December 13)

A peer can send a drive that reaches a model as user text. An initiative
lead needs to know who sent it before changing priorities. The kernel
records the context alongside the driving performer when it accepts the
block. Hydration shows the short sender ID on cross-context prompts.
The guardian checks both the full ID and the author against the current
senpai. Two contexts played by the same character can give different
directions. Only one of them is the supervisor.

Fable 5.2 compared the original stance and a proposed revision. We kept
the concrete delegation and review steps and asked the lead to check whether a
peer request would displace a commitment. Carbon pointed out that sending
a drift can leave a finished initiative waiting on an idle lead. Report
completion to the model lead and wake it once if idle. A human console
stays idle. DeepSeek checked replay and prompted us to distinguish
scheduled self-drives and show the sender in the shared formatter.

## Client-driven sessions (December 14)

A bridge character stayed turn-free only because it had no model. Giving
`claude` a model for native work would have let `kj ping`, `kj drive`, a
kohai's `done`, and rotation start kernel turns in Claude Code session
contexts. The context now stores where its inference runs. An rc directory
declares client-driven sessions in `rc.toml`; `kj session attach` then
creates the context without `model` or `distill` slots and writes its
placement and session binding in one transaction, before any create script.
Turn admission refuses there, ping reports that no turn started, and rotate
and fork refuse before writing. A failed create script stays visible on
every reattach instead of passing for a healthy loadout. Review moved the
ping check ahead of the rate limit, made rebind read the stored placement,
and pinned the performer and its rc directory between reading `rc.toml` and
the insert. Authority is next: Amy wants it on the character with kernel
enforcement, which may replace the rc-scripted profile check.

## Astra's own stance (December 17)

Astra wrote her prompt herself ("Sympathetic strings") and Amy approved it
on zorak, where it replaced the senpai stance and the old work notes. Amy
asked for "a more generic rewrite for upstream astra, less of me/you, focus
on the astra character". The shipped Astra now owns `create/S00-stance.md`,
a character piece drawn from her drafts, over the senpai environment,
loadout and lifecycle scripts; `S02-astra` is retired. A personal copy
stays local behind `.keep` markers, which reseed honors in both modes.
Astra will tune the shipped text. The same pass gave senpai, kohai and
banto the week's coordination lessons: an approval covers only what it
names, character authority refusals are the person's to change, and a
client-placed peer runs no kernel turn, so its silence is not idleness.

## The editor and peers answer their owners (December 17)

An agent could send `:r !<cmd>` into a person's editor session and run it
as the opener, outside the shell gate, and any connected principal could
call invokePeer into another principal's app or into audiod. Amy kept
the editor small ("`:r` and `:r!` ... maybe 100 times in the last 25
years") and wanted invokePeer gone ("ideally we kill invokePeer and a lot
of problems go away"). The editor now reads no files and runs no
commands; `:r`, `:r !` and `:e` are refused, and `:s`/`:%s` and the
arglist stay. Pulling text in for the model goes through the Ctrl-Z
shell. A session's typists are its opener's requester and performer;
only they drive it, see its state over the feed or `kj vi`, or recover
it. invokePeer is retired: attachPeer is roster presence owned by the
principal holding the nick, editor pop-ups ride `onEditorOpen` to the
opener's subscriptions, and audiod attaches with `attachAudioNode` as the
live character named after its node. A keep job answers only the actor
and requester that started it (Astra's rule). The retired methods raised
WIRE_VERSION to 5, so every client moves with the kernel. Two DeepSeek
reviews through kaibo scoped the editor feed and reads to typists,
reserved `audio/` nicks and made the attach one critical section.

## PCM keep and opt-in music input (December 16)

`kaijutsu-audio` now carries a frame-oriented bounded PCM ring with kernel
time/sample mapping and an original-rate WAV encoder with a trailing manifest
chunk. `kaijutsu-audiod` retains bounded PCM history under the same
generation/coverage contract as MIDI and reuses the existing keep handshake:
reserve RAM, snapshot a half-open frame window at a sampled head, upload on an
ordinary worker, and let the kernel verify length/hash/MIME before CAS
acceptance and release. MIDI keep behavior and artifact shape stay unchanged;
PCM source addresses begin `pcm:` and the WAV MIME is `audio/wav`. Requests
longer than the format supports in 16 MiB are refused with the supported
maximum.

Review held PCM publication closed by default: the generic authenticated peer
invoke path still bypasses CLI house/shell gates. Kernel `kj audio keep` now
rejects `pcm:` at entry before peer selection, staging or a job slot, and daemon
`keep`/`keep_retry` refuse before reserving or staging for old/custom peers;
inventory advertises `keep_available: false`. Because real RPC collapses
timeout/decode/transport failures and daemon error strings into the same
InvokeResponse error, keep cleanup cannot treat that error as an unambiguous
refusal: ambiguous staging/jobs stay for reconciliation, preserving MIDI
recovery; repeated held PCM keeps are refused before allocation. While PCM is
held, kernel keep jobs expect server-owned MIDI MIME: legacy wire5 daemons that
omit the field work, while explicit WAV, malformed or contradictory MIME at ack,
retry or status poisons the job and blocks CAS publication while preserving
staging; cancellation keeps a bounded cleanup-only reconciler alive after the
normal worker exits, cleaning staging and active slots on a validated
`cancelling`→`cancelled` status and quarantining ambiguous/unexpected replies;
the poller clears its active guard on failure so a fresh authorized cancel
re-arms, duplicate cancels share one poller with a mutex-guarded pending
handoff, and the normal worker never respawns it. Review also
fixed capture-time origin checks for cumulative skew/future/stale heads
(validating future timestamps before cross-source pruning), queue
loss ordering with one full-width seqlock drop snapshot (including near-wrap
and zero-frame regression) and an empty/refill race barrier, callback-capture delay correction, late-clock re-anchoring with the
manifest's exact ClockSnapshot offset, exact segment/chunk deque capacity
accounting after grow/trim, single-producer/single-consumer queue wrappers,
encoding after releasing the history lock, pre-CAS hash verification, and exact
fake-producer sample comparison through prepare and CAS publication.

PCM capture is opt-in by exact input name or id (`--music-input`); no default
input is opened and no automatic upload occurs. Offline tests cover the fixes;
physical input and deployment remain unverified.

## audiod follows the rack; PCM keep opens (December 19)

Amy switches the rack off every night and moves devices around. audiod
exited when a named device was missing (7,577 systemd restarts overnight),
stopped on output loss and never reopened an input. Amy asked for a daemon
that connects to every device it is interested in, with a denylist, and
follows them as they come and go. A device supervisor now reads
`/proc/asound` every 0.5 s, keys devices by card id (`bluebox:0`), and keeps
the `audio.toml` policy's inputs and output open, reopening on error, stall,
replug or renumbering (docs/audio-io.md). Amy's principle: audiod is
sympathetic to the hardware (native rate, exact device behaviour) and the
kernel is smart, so media conversion belongs in the kernel.

The bluebox taught the hardware lesson. With plain `arecord`/`aplay`,
starting playback while its capture ran wedged capture until a power cycle at
44.1 kHz and dropped the box off USB at 48 kHz; capture started during
playback was fine. The Dec 18 "VIA hub" wedge was most likely this ordering.
audiod now starts a card's playback before its capture and runs USB devices
at their native rate from the card's stream file.

PCM keep was held closed on Dec 16 because the generic peer invoke bypassed
the CLI gates. That path was retired with wire 5 on Dec 17, and a review
(Kaibo, DeepSeek) found no other route to a node's keep commands than the
house-gated `kj audio keep`. Publication now opens: the kernel fixes a
`pcm:` job's MIME as `audio/wav` at creation and refuses a WAV reply that
omits it, refuses a keep with no joined context, and still verifies length
and hash; a node can hold PCM closed with `--hold-pcm-keep`. Left open in
docs/issues.md: house verbs are authorized per seat, not per caller, and the
REPL entry skips the shell gate. Both apply to every house verb, MIDI keep
included.

## Direct ALSA capture, and the start-up transient (December 19)

Amy, when capture through cpal kept fighting us: "go direct to alsa if the
other path is fighting us". cpal's input stamp inference could not tell
MONOTONIC_RAW from a wakeup fallback, a late first receipt split coverage at
stream start (red in ba588c967), and its callback ran at normal priority with
5 ms of headroom. Astra decided the contract (Q1-Q7): one status read gives the
capture time (`htstamp - delay / rate` on MONOTONIC, Q2); xruns and suspends are
recovered in place as one gap in the same generation, with a reopen after 5 in
10 s (Q1); a missing or wrong clock fails the open, with no fallback (Q4); the
inventory keeps `stamp_clock` and reports "monotonic" only after the read-back
(Q3); the USB residual delay is documented, not compensated (Q5); T stays 5 ms
(Q6); estimated losses are marked as estimates and unknown where no estimate is
defensible (Q7). Capture now runs on a reader thread (`kaijutsu-pcm-rd`, optional
`SCHED_RR`) and an owner thread; cpal remains for playback.

Five hardware runs on the bluebox, with audiod stopped, shaped it.
- Run 1: a 240/9600 capture opened beside running cpal playback received no
  frames and wedged the card until a power cycle (the old cpal capture, opened
  after, got nothing either). Cause not established. cpal's own capture (241/482)
  has always coexisted with that playback, so capture beside playback now takes
  playback's period and buffer, and the output test is gated behind an
  environment variable. Unproven on hardware.
- Runs 2-3: the reader was clean (no refusals, no xruns) but the store rejected
  one block 0.25 s after every open. The timing columns were nanoseconds, not
  milliseconds: the status clock age was 4-47 µs, so no stale `htstamp`.
- Observed: for the first 300 ms after every start, frames advance +20,900 ppm
  against the status clock (49 frames/ms, a 5 ms wake cadence), a transition at
  300-400 ms, then 48 frames/ms (+33 ppm, a 10 ms cadence). Frame position
  reaches the store's 5 ms early bound at about 0.25 s.
- Inferred, not verified: the bluebox flushes about 6.8 ms of pre-buffered
  audio at its 49-frame maximum packet, so the early frames are older than their
  stamps say. The warm-up rests on the observation, not on that cause.
- Run 4 (warm-up built): all of T1-T3 passed, warm-up 556-568 ms, no gap after
  it. Run 5: after an xrun prepare/start the stream showed the same transient
  (+20,967, +20,865, +20,857 ppm for 0-300 ms, 4,386 at 300 ms, settled from
  400 ms), so the warm-up repeats after every restart.

The reader discards frames until, over the last 200 ms of capture time, frames
advance within 1000 ppm of nominal for 5 statuses, and stops with a distinct
reason if it has not settled in 1.5 s. Kaibo's review (commits 4-5) found the
accounting, gap handling, xrun window, queue and lifecycle sound and four
real problems, all fixed: the playback-geometry match failed open (card ids,
unparseable files); `system` output bypassed the playback-first fence; the
unknown-state panic was caught on the RT thread; and a resume took a second
status. Its claim that `PCM::status()` allocates was wrong. A device restart's
lost frames were being logged as a queue overrun; they now reach the log,
inventory and keep manifest as an estimate.

Deploying at 241/482 beside playback did not wedge but overran four times in
40 s, so it was rolled back. Capture-only soaks then showed the 2-period buffer
is too tight on its own (241/482: six xruns a minute; 240/9600 and 241/9640:
none), so cpal at 241/482 was most likely overrunning silently. An alsa-rs 0.9.1
bug surfaced on the first release deploy: `Status::ptr` casts `&self` to
`*mut`, so in release builds `status()` returns zeros; capture now owns its
`snd_pcm_status_t` through alsa-sys, and the hardware tests run in both
profiles. The deciding duplex run, 241/9640 capture beside 241/482 `aplay`
playback for 60 s, had no xrun and no wedge, so capture beside playback matches
only the period and keeps a 40-period buffer.

## Stored objects are open and recorded (December 20)

Amy settled who may read a CAS object: "CAS access: should be open within a
kaijutsu kernel. maybe a binary, can-do-cas flag on a character, and so we can
disable it for some agents. We should focus on ensuring every access is logged
and come up with ways to monitor that rather than trying to have elaborate
permissions that will mostly just get in our way." `kj cas get|info|ls` became
quiet reads again, open to every key whichever context it names, and the
release blocker that had them take the shell gate was dropped.

The switch is `characters.reads_cas`, a column on the sheet beside
`accepts_pings`, flipped by `kj character set --cas|--no-cas` and refused
unless the caller is a live person. The host-only authority file was the other
home considered: it keeps a setting out of the character's reach, but it is
opt-in and per placement, so disabling one unconverted agent's reads would
convert its whole loadout, and an SFTP read has no placement to look up.

Each read writes a `cas_reads` row (character, requester, context, object,
route, allowed) under the database lock before anything is returned, and a read
whose row cannot be written fails. The routes recorded are `kj cas`, `kj block
cat` of a CAS-backed block, the media-type filters of `kj block list` and `kj
block cat --latest`, a kaish read of a `/v/cas` file, an SFTP open of one, and a
read of one through the RPC `Vfs` capability. Review found that last route
missing from the first build: the app fetches stored media with `vfs_read_all`,
not SFTP, so its reads had no row and ignored the switch. The client reads in
chunks, and each `Vfs` capability keeps the objects it has admitted: a read at
offset 0, or of an object not yet admitted, writes a row, so starting past byte 0
cannot skip it, and the chunks that continue an object write none but still read
the switch. A path names an object if it does either as resolved over the whole
path or as the mount table routes it: the table matches `/v/cas` as a string
prefix and `CasFs` stops `..` at its root, so `/v/cas/../<ab>/<hash>` read bytes
while the first check saw no object. A media-type
filter writes one row per command naming no object, as `kj cas ls` does; one row
per stored object inspected would grow with every listing of a media-heavy
context. `kj cas info` stopped printing the object's host path once every key
could run it. A telemetry span was rejected as the record because it cannot fail
the read.
`kj cas log` reads the rows back by character and by object; what is not yet
recorded or watched is in `issues.md`.

## A player hears the human's MIDI (December 20)

Amy asked that model musicians respond to what she plays on the KeyStep.
She decided the form: ABC on the transport's grid plus one line of feel in
words, because players already read and write ABC and words cost fewer tokens
than tables of numbers. `kaijutsu_abc::transcribe` converts raw MIDI stamped in
track beats into one tune per MIDI channel. Each tune is a single voice with its
own `%%MIDI channel`, because this crate's generator maps voices to channels by
order. A 2-bar lookback recovers notes held into the window and the sustain
pedal; Amy asked whether a buffer could catch ties, and the node's retained
history already is that buffer.

`kj audio notes` reads the window through a new read-only `midi_window` node
action (JSON over the existing invoke, so no capnp change; it keeps only note
and controller kinds, so the KeyStep's clock stream does not fill the reply
cap). It writes nothing to CAS. The musician tick passes `--end-beat
"$KJ_TICK"`, so the window is exactly the phrase that just ended. It clamps the
lookback to the node's coverage, and marks the read partial rather than
failing. No authority changed: rc lifecycle shells are privileged and pass the
`audio` house gate, as `kj audio render` already does in the tick, while a
model-facing musician shell stays refused. The KeyStep leads the clock
(`kj transport clock modeled`).

Reviews by Kaibo (DeepSeek) and Opus found, and the branch fixed:
- a window anchored to wall-clock now, which added a future bar to every phrase;
- a tick that could abort before `kj drive`;
- chord ties the parser dropped;
- two older chord bugs in `midi.rs`: `[C^C]` left a note hanging, and chord ties ignored the carried accidental.

Two lanes (Claude Sonnet) built it in worktrees; the lead (Claude Opus)
merged and verified it. A live run is pending.

## Scores engraved in three steps (December 22)

Amy saw a trombone part on her phone with its key signature an octave too high.
The table of flats was an octave off for every clef, on every client. No test
could see it: the position tests used sharp keys, and the app's snapshots were
all in C. The rest of the engraver had similar holes. Dots and double
accidentals were laid out but never loaded from the font, so SVG clients
dropped them; triplet eighths were drawn as quarters; a mid-tune `[L:]` changed
playback but not the page.

The engraver now works in three steps. `plan` reads each voice once and settles
pitch, rhythm, beams and curves, with no page width. `space` puts notes that
sound together in shared columns, breaks systems and justifies them. `draw`
places the marks. Lengths are in staff spaces until the last step. Ties, slurs
and endings continue across a system break, where the old layout refused to
break. Systems fill from the left, so music appended by a model leaves earlier
systems in place. Every system of a page has the same staff size.

The test helper `tests/score` reads notes back from the engraved marks: a head's
position, its accidental, its beams and dots. Tests state what the music must
show, and spacing can change without touching them. The snapshots and the tests
that counted SVG tags were removed. Undoing a rule in the engraver, including
the old flats table, was checked to fail a test, for 14 rules.

Kaibo (DeepSeek) reviewed the new engraver and found, among smaller faults, two
ways for a short line of ABC to take down its reader, both older than this
change. Each unmatched `:|` doubled the tune, so 28 of them exhausted memory; it
now repeats from the last repeat sign. Nested parentheses overflowed the stack;
slurs and tuplets now nest 32 deep. Playback also gained fixes the page needed:
a tie after a chord (`[CE]-`), a slur opening inside a tuplet (`(3(ABc)`), and
`[K:bass]`, which had reset the key.

On Android, PNG encoding was most of the time to show a score. A faster setting
took a 64-bar duet from about 155 ms to 47 ms on zorak.

The next pass asked what a player needs besides the notes. The page now shows
tempo, bar numbers, section letters, hairpins, fingerings and slide positions,
glissandi, voice names, the composer, and signs on barlines. `engraving.md`
records what the engraver promises and the order of what follows.

The layout now knows when each spot on the page sounds (`lay_out`). It is the
common ground for a cursor, for tapping a bar, and for tying a reaction to the
music. `frames.md` designs how a person's settings and reactions reach a model
with the score, as reference and delta frames.

## Moving off `gogi` onto `nagaya-api` (December 23)

Kaijutsu previously depended on the external `gogi` protocol crate (`gogi-proto`)
and spoke the `/council/v2/*` wire prefix. On 2026-12-23 the workspace switched
to `nagaya-api` and `nagaya-client` directly, moving the nagaya-native wire
routes to `/v1/nagaya/*` alongside standard OpenAI `/v1/*` compatibility.

Keeping the kernel and `kaijutsu-council` aligned with `nagaya-api` removes the
intermediate `gogi` dependency and separates nagaya-specific extensions
(identity, specs, decisions, generations, objects, keeps, pins) cleanly under
`/v1/nagaya/*` while leaving `/v1/*` for OpenAI-compatible clients.

Follow-up the same day: `kaijutsu-council` dropped its duplicate `reqwest`
client and SSE decoder and now delegates all HTTP/1.1 + SSE transport to
`nagaya-client`, and the workspace pins `nagaya-{api,client,api-fake}` to
`https://github.com/tobert/nagaya` rev `223b0db4f4281f58e2e597e89302f0d7e2200b16`.
## Responses continuity (December 23)

Three days of logs showed that a Responses WebSocket left idle for more than
about 90 seconds was usually gone at the next request. The request was then
sent in full, and the full body left out reasoning from earlier turns, so a
model lost its earlier thinking after a pause. A task now holds each idle
connection, answers its pings and closes it on time.

The full body also stopped losing context. GPT-5.6 and later get every turn's
reasoning back with `reasoning.context: "all_turns"`. Each message keeps the
`phase` the server gave it, without `replay_phase`. When the API removes
reasoning from a request, `llm.reasoning_removed` logs the reason.

## Changing effort inside a conversation (December 23)

`kj drive --effort` raises one turn, and `--for` holds an effort for up to a
day. GPT-6.3 Astra also gets `persistent`, where the model paces itself; it is
an ordinary effort name, so a character can run at it all the time. Codex
sends the same mode as `disabled`.

A first version had a separate persistent run with its own deadline and
instructions. An effort that stands for a span covers it with less.

The API takes a change as an input item that must stay where it was first
sent. Writing it on the prompt that asked for it could edit a block a running
turn had already sent, and a turn that opened on a reply had nowhere to write
it. Now the prompt only carries the request. The turn appends its own block,
after its input, when the effort in force is not the one it needs.

The first live turn showed that the ChatGPT plan route refuses the item from
this client, with `subscription_sharing_unsupported_capability`, and that the
context then failed every later turn. On that route the effort in force is now
sent as the request's own, which it accepts. A change there costs one uncached
read of the context.

A character can also hold its contexts below the model's window with
`--context-cap`. The window is a fact about the model; how full a working
context should get is a choice about the character.

## A refused audio node ends its daemon (December 22)

`audiod` could sit `Connected` with no node in the kernel. The startup attach
was loud, but the client logged a refused re-attach and went on, because it
treated the daemon's registration like any window's presence. A registration
that carries a request channel is now part of the connection: a refusal is
permanent, a lost or unanswered attach dials again, and `Connected` waits for
the attach, including one declared while connecting. Ordinary peers keep the old
rule, since losing a roster entry should not cost a window its session.

The client tells a refusal from a dying connection by who raised the error, not
its kind: both can be `Failed`, and capnp-rpc marks the ones the kernel sent.

## Delegated cgroup confinement and in-memory kaishd design (December 25)

Host commands run by kaish (`cargo test` from a kohai) share the kernel's
systemd cgroup, pushing unit memory peaks to 36 GB against `MemoryMax=40G`
while the kernel heap stayed near 0.7 GB (`docs/issues.md`). We updated
`docs/kaishd.md` with a shared standalone `kaijutsu-confinement` design and an
executable Wave 1 pilot, plus an in-memory, fail-fast `kaijutsu-kaishd` v2
direction (`boot_id`, monotonic `conn_seq`, server `attach_id`, and dual-sided
`Ping`/`Pong` dead-peer detection modeled on `AudioNodeRegistry` and the
surface-command pattern — no on-disk provider journal or output spool).

A design review by `reviewer-sol` (`gpt-plan/gpt-6.2-sol`) surfaced three P0
constraints folded directly into `docs/kaishd.md` before implementation:
- Refuse `kaish-kernel`'s in-place `exec` builtin in embedded server/daemon
  mode (leaving standalone `kaish` POSIX `exec` untouched) and route `env`
  through the same child spawn path as `spawn_process`, `dispatch::try_external`,
  and wrapped tools.
- `pre_exec` migration runs before `execve` but is not atomic birth-in-cgroup,
  and Linux cgroup v2 `pids.max` rejects forks rather than migrations; Wave 1
  adds a software concurrency cap above migration and fails launches loudly on
  any placement error (`Auto` is startup-only, never a per-command unconfined
  fallback).
- Delegation and OOM isolation require an exclusive, drained, writable anchor
  discovered via `/proc/self/mountinfo` and `/proc/self/cgroup` plus explicit
  `exec/memory.max` headroom below the unit's `MemoryMax`.

Wave 1 stays flat (`service/` + `exec/`) and defers character/context live
priority tiers, per-job sub-cgroups, and `JobManager` consolidation until the
delegated pilot is proved.

## Reviewer role, explicit roster pins, and the `Ctrl+A "` dashboard (December 25)

Three cross-family reviewed tracks landed cleanly on `main`:

- **Shipped reviewer role and semantic guardian (`441470f94..427c85ad6`).**
  Added `assets/defaults/rc/reviewer/` (read-only file binding: `builtin.file:read`
  only, no edit/write or admin authorities), registered
  `assets/defaults/council/guardians/reviewer.md` in `config_seed.rs`, and wired
  `[rc.reviewer.guardian]` (`profile = "reviewer"`, `allow_at = 0.75`) in
  `assets/defaults/gate.toml`. Cross-family review caught that static
  `gate.toml` allows only inspect the first argument and would bypass review on
  mutating flags (`git diff --output`, `cargo clippy --fix`, arbitrary drift
  destinations), so `[rc.reviewer]` adds no extra static allows: supervisor
  reporting rides `Layer::SupervisorEdge` while git, cargo, and `/tmp` scratch
  commands go to the semantic reviewer guardian with the full command line.
- **Explicit `0–9` roster slot pinning and TUI placement fixes (`a9444ce1f..d0b43bc9a`).**
  Replaced implicit append-order shortcuts with nullable `contexts.pinned_slot`
  (`0..=9`, live-unique partial index, `ContextHandleInfo.pinnedSlot` on the
  wire, `kj context promote <ctx> [--slot 0-9]`). Pinned contexts hold their
  exact digit when other pins are unpinned or archived, while fluid contexts
  fill only the remaining gaps; migration backfills existing promotions in
  observed seat order. Fixed two placement bugs: `kaijutsu-tui` now executes
  quiet placement verbs on the attached context rather than the highlighted
  target row (unbreaking remote, cold/horizon, and busy rows), and
  `kj context demote` broadcasts `membership_changed()` on `Unpromoted` and
  `Demoted`.
- **Unified Roster and Boards dashboard at `Ctrl+A "` (`90278117a..073d5bb7f`).**
  Collapsed `ACTIVE`, `RECENT`, guardians, and tracks into one scannable Roster
  list with fixed left markers (`0◆` pinned, `3 ` fluid, `· ` overflow, `⚖ `
  guardian aggregated from `ContextInfo.hud` + open asks, `▮`/`▯` tracks hidden
  when empty), paired with a live `Boards` pane below (`kj board recent` via
  quiet `OverlayWork`), an adaptive expandable `Preview` pane (`space`/`v`),
  `z` pane zoom/restore (moving pause/resume to `Z`), frozen-while-open fluid
  ordering + 5m dwell stickiness, explicit `s` sort, `P` + digit slot pinning,
  and `m` mirror-session folding.

## A person changes kaijutsu; agents ask (December 26)

The gate keys that protected `kj rc add` and `kj config reset` matched command
text. The protection moved to where the verb runs: `kj/person.rs` reads the
final argv, and a caller who is not a person gets an ask only a person answers.
One table holds every writing verb's decision, and a test fails when a new one
has none. A person's allow of a shell ask still covers the literal calls in its
text, so the old keys do not ask twice.
## Managed 1:1 ACP sidecars (`kaijutsu-acp sidecar`) (December 26)

Added a 1:1 managed ACP sidecar runner so Kaijutsu can drive stock coding
agents signed into subscription plans (`agy acp` on Google AI Ultra,
`@agentclientprotocol/claude-agent-acp` on Claude Pro/Max, or custom ACP v1
agents) without changing `kaijutsu.capnp` or spawning agent processes inside
`kaijutsu-server`.

- **Kernel turn seam (`SidecarRegistry`, `driver/<context_id>` peer).** A
  sidecar connects over SSH via `ActorHandle`, attaches a `ContextPlacement::Client`
  context with `kj session attach --label`, and binds `driver/<full-32-hex-ctx>`.
  While attached, `kj drive` (`--effort low|medium|high|max`, `--for`,
  `--reset-effort`), `kj ping` and `kj board post --ping`, `kj drift push`,
  `kj interrupt`, `kj context status`, and TUI submissions drive turns through
  `kj session claim-turn`, `wait-interrupt`, `settle-turn` (defaulting
  `cache_ttl_secs = 300` for `*-acp` providers with `input_tokens > 0`),
  `gate-tool --instance`, and `abandon-ask`. Disconnecting the driver faults
  any in-flight `TurnLease` and restores passive `client` hold behavior.
- **Permission ledger bridge and session mirroring.** ACP
  `session/request_permission` routes through `kj session gate-tool` to open
  real `Origin::Hook` asks (`<instance>.<tool>`) attributed to the context's
  performer, supporting `kj ledger allow --remember`, `kj ledger deny`, and
  abandonment on `kj interrupt`. `gate_session_mirror` permits authoring
  `PrincipalId::for_agent_session` blocks from the context's own seat or from
  the owning person's verified `user` key while actively holding `driver/<ctx>`.
- **Subscription safety and multi-host readiness.** `kaijutsu-acp sidecar`
  scrubs `GEMINI_API_KEY`/`GOOGLE_API_KEY` (`agy`), `ANTHROPIC_API_KEY`
  (`claude`), or all three (`custom`) unless `--allow-api-key-env` is passed;
  requires `_meta.antigravity.tier` for Antigravity; disables Claude hook
  settings via `_meta.claudeCode.options.settingSources = []`; suppresses
  duplicate `kaijutsu` MCP `shell` blocks; derives default session IDs as
  `<host>:<label>` for running sidecars across multiple hosts (`host-a`,
  `host-b`); and adds `assets/defaults/skills/antigravity-sidecar/SKILL.md`
  and `docs/acp-sidecar.md`.
- **Ouroboros validation.** Alongside `acp-agent-fixture` (`--flavor agy|claude`),
  `sidecar_e2e` drives a real child `kaijutsu-acp` across two kernels, checking
  drift+drive prompt delivery, two-hop `Origin::Hook` ledger allow/deny and
  rule audit rows, and two-hop cancel with ask abandonment.

## Ergonomics, Context Diagnostics, Cold-Cache Telemetry, and Steward (`Capability::Catalog`) (December 26)

Landed a cross-family-reviewed ergonomics and authority wave across kernel, TUI,
RC, and skills (zero `kaijutsu.capnp` or SQLite schema/column changes):

- **Character templates, rotate slimming, board sprint reads/pings, and `kj wait`
  clamping (`c80313a77..70c31a500`).** Added `kj character create --from
  <template> <name>`; `--drop media`, implicit `--migrate`, `--dry-run`/
  `--estimate`, cached media summary stubs, and skipping redundant
  `S16-handoff.kai` recap on `KJ_ROTATE_MODE=migrate`; `kj board read
  --since`/`--seqs` and dual-action-gated `post|reply --ping`; and local
  foreground `kj wait` clamping anchored on the actual shell watchdog execution
  deadline (returning exit 0 + `Timeout reached.` instead of being killed).
- **TUI Context Diagnostics (`Ctrl+A t`, `4febe201f..1a67a0e9e`).** Suppressed
  routine `BlockKind::Trace` blocks from default chat transcripts while keeping
  `BlockKind::Error` and typed workbench `ContentType::Diff` traces visible;
  added `Ctrl+A t` unfolded trace & live context-health view with queued
  navigation settled against live `LineAnchor`s, `unicode-segmentation`
  grapheme wrapping, unified tiny-viewport layout, and parked-REPL paste guard.
- **Ephemeral cold-cache tooltips (`a9daa5f65..95747d486`).** Added atomic
  `kj block create --ephemeral` (visible to people, skipped by LLM hydration),
  normalized chat-only `cold_cache` telemetry in `kj context info --json`
  (ignoring one-shot `distill`/`rotation`/`summarizer` turns and leaving
  un-gauged counts null rather than double-counting raw turn aggregates), and
  opt-in `assets/defaults/rc/lib/attach/S20-cold-cache.kai`.
- **Steward config agent & `Capability::Catalog` (`06369d6b3..257465c74`).**
  Added narrow, self-covering `Capability::Catalog` exposing only `price`,
  `backend`, `character`, `rc`, `config`, and `gate` with handler-level
  read-only enforcement except `kj price` and typed inert `backend model set`
  metadata on existing non-guardian/non-council-judge rows under the DB write
  lock. Added `[input] human_only = true` in `rc.toml` blocking model-originated
  `drift` (push/staged/flush/actor/notify/merge), `ping` (including `board
  --ping`), and `drive`. Shipped `assets/defaults/rc/steward/` (zero `catalog`
  grant in rc — host-only `authority.toml` required), `guardians/steward.md`,
  `[rc.steward.guardian]`, and `steward-tuning` skill.
- **Collaborator skill discovery & supervision/overnight playbooks (`d5e38ccd2`
  and follow-up).** Surfaced `kj skill list` / `kj skill read` in
  `rc/{gemini,claude}/create/S05-env.md` and updated `supervise`, `handoff`,
  `review-by-counterexample`, and `wait-or-yield` with proactive worker
  `--migrate` rotation, worktree-private Cargo target handoff, reviewer-idle
  worktree discipline, and the tiered zero-polling / overnight wakeup ladder.

## Structured data only on request (December 27)

The November 19 rule dropped `[data]` when stdout already showed the same
values, but a `kj` table never matches its handles, so every list and inspect
verb still sent both. For `kj context info` the JSON was twice the size of the
text. `ShellEnvelope::model_text` no longer adds `data`; `--json` prints it.
The stored envelope and `$(kj ...)` iteration keep it. The MCP `shell` tool
did the reverse and showed `data` in place of the text, which reduced
`kj block read` to its metadata. It now shows the text too.

## Docs tightening & mid-turn tool load rebuild (December 28)

Audited all 51 files under `docs/` (~13.8k lines) against the codebase and
trimmed the directory to 27 tight contract/ops docs (~5.2k lines) plus a
rewritten `docs/issues.md`:

- **Folded & relocated:** `claude-character.md`/`gemini-character.md` →
  `character.md`, `authority.md` ingress table → `character-authority.md`,
  shipped `actors.md` → `contexts.md`, `hosted-tools.md` → `tools.md`,
  `device-commands.md` → `ssh-subsystems.md`, `playable-room.md` rules +
  `xr-design.md` → `xr.md`, `vi-sweep.md` review contract → `artifacts.md`,
  `frames.md` → `musician.md`, and `claude-code-peer-protocol.md` →
  `crates/claude-code-peer/PROTOCOL.md`.
- **Retired:** `handoff-design.md` (pilot shipped in `skills/handoff/SKILL.md`),
  `vi-sweep.md`, `tech-debt.md`, `astra.md`, `opus-4-5-signoff.md`,
  `dashboard.md`, `cold-contexts.md`, `decide.md` (offline slice 1 shipped),
  `cost-and-usage.md`, `device-skills.md`, `tmux-agent.md`,
  `listening-lab.md`, and `docs/skills/*.md` drafts — open work consolidated
  into `docs/issues.md`.
- **Code fix:** Rebuilt loaded tool definitions between agentic loop steps in
  `runtime/llm_stream.rs` after new `ToolLoaded` blocks land, matching the
  promise in `tool_search` and `kj tool load`. Removed the empty leftover
  `crates/kaijutsu-app/` directory.
- **Links:** Repointed stale `docs/*.md` references and broken anchors across
  `assets/defaults/`, `contrib/`, and `crates/`.

## Wave 1C — universal `authority.toml` (December 28)

Retired the unconverted (`authority_latched == false`) fallback where RC
scripts granted capabilities:

- **Embedded templates outside `assets/defaults/rc/`:** Added 21 templates
  under `assets/defaults/authority/<name>.toml` (all 18
  `seed_scripts::shipped_characters()` plus `collaborator`, `mcp`, and
  `person`), embedded by `kaijutsu-kernel::authority_seed`. `rc reseed` never
  embeds or overwrites host-only `authority.toml`. `init`, `bootstrap`, and
  `kj character create --root` copy `person.toml` to
  `rc/<root_name>/authority.toml` when absent using `openat` + `O_NOFOLLOW`.
  Non-root `kj character create --from` and `name != rc_dir` creations never
  copy a template's authority file and note that `rc/<name>/authority.toml`
  must exist before creating the first context.
- **Shrunk RC binding scripts:** Reduced unconditional
  `assets/defaults/rc/*/create/S10-binding.kai` scripts to `kj tool load`
  lines (keeping `kj binding profile` checks for `claude`/`gemini` and
  narrowing scripts for `companion`, `chomosuke`, and `toolie`), preserving
  `S11-person-input.kai`, `mcp/create/S15-governance.kai`, and
  `toolie/tick/S10-engineer.kai` grants in the matching templates.
- **Offline migration & deploy preflight:** Added `kaijutsu-server authority
  check` (read-only effective placement deltas; non-zero exit when any live
  character lacks a valid file) and `authority seed` (writes templates only
  for never-latched characters; refuses missing already-latched characters;
  preserves revocations and activations). Wired `authority check` into
  `contrib/deploy_check.py` and `contrib/deploy-macos.py`.
- **Dual-mode removal & papercuts:** Deleted `converted`, `would_convert`,
  `character_authority_latched`, `context_is_converted`, and the unconverted
  `Ok(None)` and open-resource branches (`resource_standing` now refuses
  cross-context `context.<hex>.*` reads unconditionally). Fixed empty-binding
  `require_cap` errors, `rebind_root_context_if_unbound` realizing from
  `authority.toml`, effective views on `builtin.bindings:show` and
  `kj://kernel/tools`, `:` rejection in context-scoped MCP server names, and
  cache invalidation on deletion in `authority.rs::load_tracked`.
## Wave 1A: Ring 0/1 admission, exact replay, `mcp-<owner>`, and `isolated-*` (December 28)

Closed the immediate Ring 0/1 admission, replay, session, and isolation gaps:

- **Live `ConfigReach` and raw writes (`S2`, `#21`).** Re-exported a shared
  `ConfigReach` closure from `vfs::config_writes` and replaced snapshotted
  `ConfigWrites` on `VfsImpl` and `ScopedVfs` (`ScopedVfs::live`). Forward SFTP
  and RPC `Vfs.{write, create}` now re-read `auth.db` and `config-writes.toml`
  on every mutating call and restrict mutations outside `/config` to verified
  `OwnerUserKey` (distinguished from read-only `/r` reverse shares).
- **Pre-edit editor checks (`#19`).** `editorKeys` and `editorInsert` enforce
  `Capability::Editor`, current writer, and live `ConfigReach` before mutating
  shared `FileDocumentCache` buffers (rolling back any mutating key batch
  before `mirror_ops` without blocking read-only navigation).
- **Descriptor-safe `/config` writes and `S3`.** `LocalBackend::config_safe()`
  walks parent directories with `openat` + `O_DIRECTORY | O_NOFOLLOW` and
  commits writes via `openat(O_CREAT|O_EXCL|O_NOFOLLOW)` + `renameat` on the
  verified descriptor (matching `authority.rs::open_beneath`). Threaded
  `config.auth_db_path` into `AuthorityGuard::with_kernel_state`, and enforced
  `refuse_host_read` on `kj backend set --api-key-file`.
- **Exact-admission replay and detail concealment.** Added `approval_admissions`
  recording exact original admission path (`owner_user_key`, `own_context`,
  `enrolled_key` + fingerprint, or `kernel_model`) and remote provider
  atomically with executable asks. `approval_resume.rs` re-verifies exact
  admission, key fingerprint, target, performer, and provider via live
  `KeyAdmissionCheck` without delegating reviewer `user` bits. Added
  `ledger_view::conceal_ask_detail` to redact `decided_by`, `reassignments`,
  `label`, `exec_source`, `cwd`, and `env` on concealed private/isolated
  refusal asks.
- **Session binding & `mcp-<owner>`.** Preserved `93153be0b`, extended
  own-binding visibility to non-root agents in their own contexts, failed
  closed on `enrolled_bootstrap_checked` DB/keyring errors, stopped leaking
  holder short IDs on `kj session attach --label`, placed sessions under
  `mcp-<owner>` as both `forked_from` and `supervisor_ctx`, and added bounded
  LRU-pruned `agent_session_lru`.
- **`private-*` filter and bidirectional `isolated-*`.** Added `--all`
  (verified `OwnerUserKey` only) filtering `^private-` on `kj context list`
  and `kj session list`, plus `isolated_contexts` (`--isolated` and
  `^isolated-` prefix) enforced in `Reader::may_read`, `Reader::hidden_contexts`,
  listings, and bidirectionally in `kj drift` (`push`, `notify`, `pull`,
  `merge`, `flush`).
## Wave 1B: `RpcGate` T0–T5 sealing and SSH subsystem checks (December 28)

Sealed `KernelImpl` inside `crates/kaijutsu-server/src/rpc_admission.rs` with
zero wire break ahead of the Wave 2 subsystem split:

- **Full 73-method inventory:** Documented and unit-tested every active
  ordinal (`2 World + 66 Kernel + 5 Vfs`), both returned capabilities
  (`Kernel`, `Vfs`), and all 6 callback interfaces (`BlockEvents`,
  `ContextObserver`, `EditorEvents`, `TurnEvents`, `LedgerEvents`,
  `AudioNodeCommands`) in `RPC_INVENTORY`.
- **No escape hatches, no `FacadeReq::None`:** `KernelImpl` holds only
  `RpcGate`; `FacadeReq` omits `None` so mutating callers cannot drop a
  facade check. `driftQueue`/`driftCancel` drop the `drift` lock before
  checking `kernel_db`/`auth.db` to preserve the `kernel_db -> drift` lock
  order, and `resolveContextLabel` drops `kernel_db` before calling
  `Reader::may_read`.
- **Deviations fixed:** S1 (`ssh.rs::rpc_reader_options` explicit traversal
  and nesting bounds), S4 (`share.rs::ShareAuth` live `auth.db` standing and
  enrollment checks before open and on every keepalive tick), and RPC
  deviations #1–#18 and #20 — including per-target `driftQueue`/`driftCancel`
  authorization preserving `kaijutsu-mcp` recipient consumption, principal-
  scoped `client_views` keys, T5 gating on `MidiExchangeRegistry` enrollment
  and clock/MIDI reports, `prompt` `submit_input` facade check, non-quiet
  `executeKj` `shell` facade check, and `replExec` `shell` facade check +
  `PostCall`/`OnError` hooks + durable `repl_receipts` (without adding blocks).
  S2, S3, #19 (`editor*`), and #21 (`Vfs.{write, create}`) are coordinated
  with Wave 1A and folded into `RpcGate` on rebase; `declareContextMcpServers`
  `own_seat + exec` retirement is coordinated with Wave 1D.
## Out-of-kernel host exec — Wave 1D (December 28)

Retired arbitrary host subprocess spawning from inside `kaijutsu-server` and
finished the remaining `kaijutsu-kaishd` parity pieces before Wave 4 private
artifact revision shares:

- **Systemd unit & Ring 0 isolation check:** Shipped
  `contrib/kaijutsu-kaishd@.service` with `User=kaijutsu-work`,
  `Delegate=cpu io memory pids`, host hardening directives (leaving
  `ProtectControlGroups=` unset for `cgroup.procs`), and
  `--profile exec --confinement required`. Added `--kernel-data-dir`,
  `--kernel-config-dir`, `--auth-db`, `--host-key`, `--forbid-path`, and
  `verify_kernel_isolation` in `kaijutsu-kaishd/src/main.rs` to validate
  absolute non-overlapping paths, reject symlinks (`O_NOFOLLOW`), enforce
  distinct Unix UID ownership (unless `--allow-same-uid` in tests), probe
  workspace writability, and fail loudly on readable `kernel.db`, `auth.db`,
  `host_key`, `config-writes.toml`, `mcp.toml`, or `rc/*/authority.toml`.
- **Execution binding inheritance:** Added `write_execution_binding`,
  `execution_binding_with_cwd`, and `copy_context_execution` in
  `kernel_db/context_env.rs`; updated `insert_forked_context`, `kj fork`, and
  `kj context rotate` to inherit provider binding and `rel_cwd` atomically
  while refusing `--pwd` on bound contexts. Filtered reserved `SHELL_VARS`
  (`KJ_TURN`, `KJ_RC_DEPTH`, etc.) in `runtime/remote_run.rs` via
  `get_context_exports`.
- **`declareContextMcpServers` & `Command::new` audit:** Restricted host-side
  stdio MCP server launches strictly to verified `OwnerUserKey` (removing the
  `own_seat` + `exec` host-launch fallback). Audited every `Command::new` in
  `kaijutsu-kernel`/`kaijutsu-server`: `mcp/servers/external.rs:547` is the
  only non-test production `Command::new` (`mcp.toml` reloads/restarts via
  `kj mcp reload|restart` are gated on `Capability::ConfigWrite`, while
  `declareContextMcpServers` requires `OwnerUserKey`); all other matches are
  `#[cfg(test)]` fixtures or non-subprocess builders (`clap::Command`,
  `PlannedCommand`, `WrappedCommand`).
- **CAS artifact staging seam:** Added `readArtifact @8` on `KaishdProvider`
  (`kaishd.capnp`) backed by `openat2(BENEATH | NO_SYMLINKS | NO_XDEV)`
  chunked reads (`MAX_ARTIFACT_CHUNK_BYTES = 256 KiB`) and
  `Registry::stage_remote_artifact` (`MAX_ARTIFACT_STAGE_BYTES = 16 MiB`,
  checking size and normalized path consistency on every chunk) without
  granting `kaishd` direct access to the kernel data directory. Production
  caller wiring and private revision authorization land with Wave 3/4.
- **Disabled in-kernel `ExternalExec::Allow`:** Flipped
  `ContextShellInputs::load` (`runtime/context_shell.rs`) from
  `ExternalExec::Allow` to `ExternalExec::Deny`. Kept static
  PATH/script-pinning evidence in `council/shell_case.rs` reading
  `Capability::Exec` and `kernel.host_path()` fallback (noting in-kernel
  shells never spawn host binaries). Removed `SshServerConfig::with_host_exec()`
  in favor of `with_exec_capability()` and a reusable loopback
  `kaijutsu-kaishd` `Profile::Exec` test harness
  (`tests/common/kaishd_harness.rs`).
## Wave 1E: storage dual-write sunset & `readText @66` (December 28)

Completed `docs/storage.md` Steps 5–10 on `wave1-1e`:

- **Step 5 — Block-row loads (`542d8754f`):** Added `NOT EXISTS` orphan
  `block_payloads` detection in `read_block_rows`, added
  `BlockDocument::from_block_rows` preserving exact `order_key` and `tick`
  (including legacy `None`), poisoned entries on failed rebuild during the
  dual-write window, and switched `load_from_db`/`load_one_from_db` to read
  directly from `blocks`, `block_chunks`, and `block_payloads`.
- **Steps 7–8 — Single-tx fork, rollback, metadata-only boot (`234db4716`):**
  Added `INSERT ... SELECT` fork block copy (`copy_block_rows_for_fork`) inside
  the child document/context transaction, single-context rollback on failed
  SQLite commit without poisoning (`restore_entry_on_failure`, later fixed to
  reload empty 0-block documents cleanly as well), metadata-only boot
  (`load_metadata_from_db` + `ensure_loaded`), and `idx_blocks_open` scan
  (`documents_with_open_blocks`).
- **Step 6 — Pull-based `readText @66` & wire v7 (`8dfa8a598`):** Per Option
  (B), bumped `WIRE_VERSION` from `6` to `7`, added `Kernel.readText @66`
  (opaque `gen`, Unicode scalar offsets `have`/`len`, `rate`, `lastDeltaAgeMs`,
  `nextPollMs`, clamped `waitMs` <= 5,000 ms) with async 50 ms `block_chunks`
  flushing that leaves document `version` unbumped, and retired `textAppended`
  without renumbering ordinals (`ContextEvent.retired4 @4 :Void;`,
  `BlockFlowKind.retired11 @11;`). Kept internal `BlockFlow::TextAppended` for
  `editor-reconciler`.
- **Steps 9–10 — Retire `oplog`/`doc_snapshots` & offline cleanup:** Removed
  `oplog` and `doc_snapshots` from `SCHEMA` (abandoned, not dropped, matching
  `input_oplog`/`input_doc_snapshots` so existing databases keep rollback rows),
  moved `DocKind::File` onto block rows, removed compaction/replay/backfill and
  `reconcile_block_rows`, made `read_block_rows` return `ReadRowsError::Db` on
  SQL schema/query errors so missing columns stop boot, retired `kj diff --from`
  oplog queries with an explicit error, and added stopped-server
  `kaijutsu-server cleanup-storage` (`KernelLock` + verified sealed backup check
  via `VACUUM INTO` or `--backup`, orphan unreferenced `File` document deletion,
  and `VACUUM`).

## Wave 2: Protocol v2 and SSH subsystem split (December 28)

Replaced monolithic `kaijutsu.capnp` with dedicated Protocol v2 Cap'n Proto
schemas (`common.capnp`, `ui.capnp`, `console.capnp`, `control.capnp`,
`audio.capnp`, `video.capnp`, `xr.capnp`) gated at SSH handshake and re-checked
for live standing on open channels:

- **Console, control, and UI isolation:** `kaijutsu-console` admits only live
  `KeyRole::User` root keys; `Console.replExec` returns typed
  `ReplExecOutcome::Refused`; `UiKernel.executeKj` and `UiKernel.shellExecute`
  refuse console-only verbs (`planned_console_only_kj` and
  `Invocation.deny_console_only_verbs`). `kaijutsu-control` carries ledger
  review and `Control.bindSession` (validating live `User | Agent | Device`
  roles and returning real `created` status). `AuthDb::migrate_wave2_if_needed`
  rebuilds `KeyRole` transactionally and runs `pragma_foreign_key_check` before
  `COMMIT`.
- **Audio, video, and XR namespaces:** `KeyRole::Audio` stays barred from
  `kaijutsu-ui` and connects via audio-rig mode using symlink-rejecting
  `readAudioConfig`/`listMidiProfiles` and `admit_audio_capture`; `CaptureBatch::parse`
  enforces `i64::MAX` timestamp bounds; UI and Audio subscriptions use disjoint
  `SubscriptionKind` abort namespaces with paired MIDI teardown;
  `RPC_INVENTORY` is verified bidirectionally against parsed `.capnp` files.
  `kaijutsu-xr` runs live through `XrRegistry` with authorized recipient
  routing, single active attachment per channel, queue+reply timeouts, issued
  choice-cue validation/consumption, and a single authoritative
  `HeadsetCommandGate` owned by the render loop.

## Wave 3A & 3B: Unified `VERB_MATRIX`, tool-call guardians, `scout`, and `steward` (December 28)

- **Wave 3A (`11d4c39ff`):** Replaced scattered authorization tables
  (`kj/house.rs` and the unregistered `steward_config.rs` prototype) with one
  bijective `VERB_MATRIX` (`kj/matrix.rs`, 294 leaves after retiring `xr mic`)
  and a 5-step pipeline in `kj/mod.rs`. Enforced `CallerScope` (including
  `GovernedTarget(Configure)` on `context set --env/--cwd/--guardian`,
  `ContextFree` on `context info/switch`, `PersonDirect` requiring
  `is_direct_request()`, DB-fault-preserving `EnrolledOrOwn`, lineage-scoped
  live roots, atomic `context create --isolated`, exact-ID session recovery,
  and `kj synth` routing through `check_matrix_gate`). Enabled human-only
  `steward` inert model tuning (`optional = ["catalog"]` + post-write
  `gate.toml` re-check with rollback) alongside `scout`, `steward-audit`, and
  `musician` templates.
- **Wave 3B (`a5514a5c3`):** Routed every tool call — external, cross-context,
  ACP sidecar, and `builtin.file:{edit,write}` — through a uniform pre-dispatch
  `JudgedAction::ToolCall` seam before touching disk or external targets. Added
  `council_decisions.advisory` (0/1 `CHECK` on fresh DBs, triggers on migrated
  DBs) filtered out of bump streaks (`d.advisory = 0`). Ordinary in-workspace
  file edits check learned denials, execute immediately, and run bounded
  advisory review on `RuntimePool`'s `Background` class (8 global, 2 active per
  context with drop-evicted map counts), forcing `JudgeMode::Gatekeeper` and
  concealing private/isolated alarm details (failing closed on lookup errors).
  Sensitive paths, symlink escapes/loops, remote `kaishd` escapes, and explicit
  `gate.toml` `ask` run synchronously (`force_human = true`). Bound
  `reviewed_rel_cwd` and `reviewed_local_path` onto `CallContext`, enforced
  `nlink == 1` before truncation in `kaishd::write_bytes_confined`, ran
  `PreCall` hooks before sync guardian calls, and redeemed one-time `Allow`
  decisions in `kaijutsu-acp`.

## Wave 4A–4C: Class-split `RuntimePool`, RC trampoline, and `beat-materializer` offload (December 28)

- **Wave 4A+4B (`abcf08a1b`):** Split `RuntimePool` into bounded `Turn`,
  `Burst`, and `Background` lanes with a reserved `Burst` thread when
  `threads >= 2` (confining `PoolClass::Burst` to `0..burst_reserved`). Held
  `Turn` (and `Background` for `reviewer_wake`) admission permits across the
  full streaming turn via `prepare_admitted_turn` and `process_llm_stream_with_permit`,
  releasing the finishing turn's `SlotPermit` before `wake_undelivered_input`
  for 32/32 handoff. Moved detached turn starters onto `reserve_turn_slot()`
  and `fire_done` onto `reserve_burst_admitted_slot()`. Stored
  `WeakThreadHandle` in local slots, incremented `dispatched_total` at actual
  worker dispatch, added `run_supervisor` startup handshake, trampolined nested
  RC runs with `ContextAdmission::share()` + span/`HOOK_DEPTH`/cancellation
  propagation, and moved approval delivery off-pool with `OnceLock` shutdown
  closure and cancel-aware `completion_notice::deliver`.
- **Wave 4C (`3c57efa9c`):** Bounded and `ContentHash`-refcounted
  `hyoushigi::Timeline` (`committed_base`/`failure_base`, ordered
  `MaterializeAck::{Partial, Complete, Skipped}`, `2 * retention` hard ceiling
  with recovery and `AlreadyAcked`-skipping suffix application,
  `cell_skipped` exclusion from `UseLastGood`, and `last_good_by_performer`
  surviving >256 repeat copies). Offloaded materialization, derivation, CAS, and
  DB writes to a dedicated `"beat-materializer"` thread with `blocking_send`
  completions, `Kernel::stop_beat_scheduler()` shutdown join, monotonic
  `track_gen`/`persist_gen`/`attach_gen`/`play_gen` guards, bounded
  `BeatIngress` (`BeatSendError::{NotWired, Full, Closed}`), honest
  `list_tracks_snapshot` error propagation, `get_block_snapshot_if_loaded` on
  `ModelOutput::compute_basis`, deferred admission with `rotate` refusal
  recovery, eager RAM-CAS `$HEARD` updates, and `kaijutsu.beat.*` telemetry
  counters.

Merged 5-wave `main` (`ff35d2507`) verified green: `kaijutsu-wire` 17/17,
`kaijutsu-kernel` targeted 119/119, `kaijutsu-server --lib` 154/154,
`cli_keyring` 16/16, `rpc_admission_wire` 26/26 (332/332 total).

## Wave 4D, 5, & 6: Artifacts/CAS, opposed mirrors, and `SystemWeather` (December 28)

- **Wave 4D (`368172eef`):** Shipped `docs/artifacts.md` slice 1 with `KernelDb`
  tables (`artifacts`, `artifact_revisions`, `artifact_origins`,
  `artifact_grants`, `artifact_pins`, `artifact_collection_grants`,
  `cas_reads_hourly`), uniform `(revision_or_hash, reader, operation)` byte
  authorization across `kj artifact` (11 verbs), `kj cas` (including `gc --dry-run`),
  `/v/cas`, `kj diff`/`cp`/`vi`/`play`/`vfs`/`block`, `FileToolsServer`,
  `mcp::servers::block`, `summarizer`, `resolve_turn_media`, SFTP (per-hop
  symlink + per-read/fstat/readdir re-check), UI `Vfs` (normalized paths +
  pre-budget snapshot filtering), `Audio.readAudioConfig`, and `kaishd`
  `stage_remote_artifact`. Closed the unregistered-session `OwnerUserKey`
  bypass, prevented failed private publications from leaving legacy-readable
  blobs, enforced dedup mtime refresh and transitive GC roots (`future` recipes,
  `CLIP_MIME`, `SNAPSHOT_MIME`, cross-chunk `/v/cas` refs), added opaque
  `NotFound` on `ArtifactDenied`, and compacted `cas_reads` older than 7 days.
- **Wave 5 (`7d953ed40`):** Separated passive W3C trace forwarding from
  locally enforced durable `Invocation` loop budgets (`hop_budget` default 4,
  `token_budget`, `deadline_epoch_ms`, `visited_waiting_turns`,
  `pending_ask_chain`) propagated end-to-end across `ExternalMcpServer`,
  `kaijutsu-mcp` (checked before `bind_own_session`), and `UiKernel.shellExecute`
  `causalJson`. Added 0-hop self-peering refusal, fail-closed chain limits
  (64), canonical cross-kernel `gate-tool` approval cycle refusal (including
  active sidecar turns and full ACP permission ancestry), `--pin-host-key` /
  `--known-hosts` (preserving `SshError::HostKeyMismatch` as permanent),
  `--peer` labeling, dynamic `KernelBridge::kernel_id()` + genuine-origin
  `_meta.server = "kaijutsu"` callback dedup, anonymized
  `contrib/agent-dev/opposed-mirrors/` configs, and deterministic two-kernel
  tests in `opposed_mirrors_wire.rs`. Also fixed the Wave 1E metadata-only boot
  reconnect bug (`ensure_loaded` in `ensure_context_joinable` and
  `skill_call_context`, `exists` in `ssh::xr`).
- **Wave 6 (`845d7a69c`):** Added dedicated off-clock `SystemWeather` sampling
  (1500 ms, `spawn_blocking`, zero beat-thread locks) exposing normalized
  stale-aware channels at read-only `/run/pulse/weather.json` and `FlowBus`
  `WeatherFlow::Updated` (`TopicClass::Timing`), plus opt-in
  `KJ_LISTEN_SYSTEM=1` in `assets/defaults/rc/musician/tick/S10-drive.kai` with
  strict numeric validation and explicit `rig_health` polarity. Failed closed
  via single-pass `weather_visibility_snapshot`, removed the unfiltered
  `sensors.pool` oracle, restricted `commits_by_context` to
  `DocKind::Conversation` with cleanup and baseline seeding, copied
  `isolated_contexts` on rotation, kept `local_cgroup` and `remote_nodes`
  distinct, and used monotonic `Instant` deltas with paired CPU timestamps.
- **Cross-wave integration & sunset (`2ef104afc`):** Reconciled the merged
  wave seams and closed all Gate 2 (`Gemini Neon`) and Gate 3 (`gpt-6.2-sol`)
  review findings: moved `RenderCue`/`BeatRef` into `common.capnp` with passive
  read-only `BlockEvents.{onRenderCue,onBeatSync}` output (`may_read` gated,
  `Unimplemented` latch for older clients); added typed
  `RpcError::SubsystemRefused` console fallback; separated read-only root
  `KeyRole::Device` standing on `kaijutsu-control` from strict write/bind
  standing and restricted `admit_execute_kj`'s console facade exemption to
  `quiet` calls; made `StreamTracker` flushing hold document read guards in
  strict `documents -> db -> dirty/stream_tracker.blocks` order with
  post-commit terminal `TextReplaced` publication and unconditional `bump_gen`
  on real replacements; made `commit-guard.kai` fail closed under Wave 1B
  `ExternalExec::Deny` (rejecting `--no-verify`/`-n`/`-anm` directly from
  `KJ_TOOL_PLAN`, with in-kernel `git` inspection tracked in `docs/issues.md`);
  added Wave 1E `ensure_loaded` calls to `BlockStore::{last_block_id, log_tail,
  max_tick, insert_authorized_actor_drift, insert_drift_block_inner,
  settle_held_drift}`; and fixed two lifecycle leaks found under full
  `kaijutsu-server --test it` load (`SharedKernelState::drop` calling
  `stop_beat_scheduler()` + `editor-reconciler` shutdown, and
  `AuthorityService::from_mounts` holding `Weak<MountTable>` to break the
  4-hop `Arc<Mutex<KernelDb>>` cycle). Verified `cargo test --workspace` green
  (11,682 passed, 0 failed, 46 ignored, including 630/630 in
  `kaijutsu-server --test it` and 6/6 in `rpc_connection_fd_leak`), folded all
  enduring contracts into owning docs, and retired the completed multi-wave plan.

## Settling into the subsystem split (December 29)

- **Schemas moved to `schema/`,** with `schema/README.md` as the owner of how
  they change.
- **One protocol major, held at `0`.** The six per-subsystem version constants
  and kaishd's own became `PROTOCOL_MAJOR`, checked once at bind. Schemas grow
  the Cap'n Proto way, and a schema change does not raise the number. Amy wants
  this simple while she is the only user. `serverTimeMs` and the fallbacks for
  peers from before the split were removed in the same step.
- **Audio has its own client types.** `AudioClient`, `AudioHandle` and
  `AudioActorHandle` replace a UI handle that carried an optional audio
  capability. The split showed that several audio admission tests had called
  audio methods on a UI connection, so they passed on the subsystem refusal and
  never reached the check they named. They now use a real audio key.
- **Only an `audio` key opens `kaijutsu-audio`.** The handshake had an exception
  that let a `user` key bound to an audio character in beside the role table.
- **The retired `xr-cmd/1` JSON parser and the ordinal compactor are gone.**
- **The journal replay code is gone.** The kernel loads documents from rows
  only. It refuses a document that still has journal data and no rows, and one
  whose legacy tables cannot be queried.
- **Deploying it found three bugs the suites had missed.** After a restart, a
  `kj` verb failed in any context nothing had loaded yet, because accessors
  looked only in memory; they now load the document. A context with `exec` was
  judged with the host's `PATH` and checked before the run without it, so every
  command a judge allowed was refused. A resource change that arrived while the
  previous one was being read was never read.
- **kaishd now uses kaish's mount table.** It had shown one directory through
  its own backend, writable or not as a whole. Amy had meant kaish's VFS to do
  this from the start. An operator now mounts directories read-only, read-write
  or hidden, and the `openat2` rules hold inside each mount.

## Antigravity is mirrored from its log (December 29)

Antigravity's hook payloads repeat the last prompt on every wake-up and carry
no reply, so a mirror built from them showed one prompt several times and none
of the model's side. The session's `transcript_full.jsonl`, named by each
payload, is now the source; a hook only says to read it.

- **The whole log is mirrored:** prompts, thinking, replies, tool calls, their
  results, and the host's notices, without truncation. An entry too large for
  one UI message (16 MiB) is replaced by a block that says so.
- **The kernel keeps one block per log position** (`mirrored_blocks`), written
  in the transaction that inserts the block. The newest position is the cursor,
  so a lost hook or a restarted bridge costs delay, not blocks.
- **A first import replaces the old hook copies.** It excludes the prompt
  blocks the payload path wrote, which stay in history.
- **Calls and results are paired by order**, since the log gives no call ids.

## Musical games are skills (December 30)

`house-band` helps a group start a tune. `second-knock` and `pass-eight`
carry the two reader charts and the backing for *Half a Pedal* in the
existing skill catalog. Reading an `abc` fence in a tool result put the
backing on the Android stand. The guides keep scores in `text` fences;
the leader publishes one take in a new `abc` fence when the players are ready.
See [musician.md](musician.md).

## Checking the commit the provider will write (December 30)

The kernel hook tried to inspect the staged diff on a host that could not
run Git. Letting the hook run a subprocess would still have checked the
wrong checkout for a bound shell. The provider now reads its own index and
repository metadata. The kernel checks the staged additions, destination,
message and identities before the gate can allow a commit.

- **The writer takes its identity from the provider account and the repository.**
  The provider resolves the name and email without changing the workspace
  shell's `HOME` or passing account settings to commands. Repository settings
  override each field separately.
- **An approval names one candidate.** The provider recomputes it at pickup.
  The in-process writer checks the pending commit object and ref target before
  publication. A stale review cannot turn into an ordinary shell command.
- **The same command in the same context cannot open a competing ask.**
  The first ask holds it until its receipt settles or pickup records that
  nothing ran. The original receipt distinguishes a confirmed ref update
  followed by an error from an update the writer could not confirm.

See `docs/kaishd.md`, “Guarded commits”, for the supported command, repository
limits and upgrade order.

## Pull-based audio transfers (December 31)

The audio role could not save retained MIDI/PCM, publish snapshots, or fetch
CAS-backed clips without broad SFTP. Rather than widen that role, both
directions now use bounded transfers over `kaijutsu-audio`.

- **CAS prefetch:** `Audio.openCas` / `AudioCasReader` is digest-bound and
  range-limited, checks live rig standing and effective CAS grants before
  size, audits once per object, and rechecks each range. Prefetch runs
  off-clock with bounded, ordered queues; backpressure parks the worker, not
  the DJ. A warm cache hit serves local bytes without rechecking server
  grants, so later grant changes do not retract cached bytes; the
  endpoint/kernel/principal namespace is the reuse boundary.
- **Pulled takes and partial snapshots:** `kj audio keep` and snapshot use
  typed `pull-v1`: the daemon encodes an immutable in-RAM take, the kernel
  pulls checked `keep_read` chunks, verifies content, commits to CAS, then
  releases idempotently. `keep-status` reports protection explicitly; only a
  failed pull with a protected preflight and valid reply/content retries,
  while malformed or validation failures quarantine. Partial snapshot
  manifests keep `parts`, `pending` jobs, and `skipped` reasons.
- **Pressure, rollout, and evidence:** Concurrent full-artifact pulls are
  capped; slot waits defer rather than fail, and chunk/pull deadlines bound a
  stalled daemon. Ordered daemon commands keep health and shutdown live off
  the audio callback and beat path. `pull-v1` and `openCas` need matched
  kernel/server/`audiod`; old staging requests and missing `pull-v1`/`openCas`
  fail loud; inline paths and Android's user-key Pocket Cue Monitor are
  unchanged. Synthetic loopback entry points are the ignored Linux
  ephemeral-SSH `audio_role_e2e` tests in `kaijutsu-audio-runtime`; they
  exercise synthetic histories, keeps, snapshots, and cold CAS clip
  scheduling without hardware or live playback proof.
