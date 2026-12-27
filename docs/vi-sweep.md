# Vi sweep: read a revision, edit its source, return to your place

## User stories and work order

- As a reviewer, I can read long Markdown at a narrow width without
  panning prose. I can find a heading or match, inspect a table or code
  block, and switch to source without losing the passage.
- As an editor, I can see where I am in the source, move by file line
  or screen row as intended, and edit without a resize changing bytes.
- As a reviewer, I can comment on an exact passage. A new revision,
  resize, or change of view cannot silently move the comment.
- As a shell user, I can `cd`, open `vi 'notes.md'` in that directory,
  and return to the same shell or unfinished conversation draft.

Do these first: (1) make the vi viewport cell-correct, then add a
source gutter, paint-only wrap and Markdown source styles; in
parallel (2) open the pinned revision in vi from chat, the ledger
or the artifact list, then (3) quote a source range and reply. Add
(4) rendered preview and true vi screen motion after settling the
source map and viewport contract. Direct vi ships before preview.
Do relative paths and feed recovery independently. No Vim mapping,
hard reflow, or REPL rewrite is needed for the first review.

## What works today

Source review at `19f36395b`. The relevant editor, kernel session and
TUI source is unchanged since `5ff701c00`. No live session or tests
run for this review. See “Ask me before you go any further” and
“ARTIFACT-1R · Read, ask and resume” in [Artifacts](artifacts.md).
The draft has nested headings and fenced examples.
It is hard-wrapped; a narrower editor still clips it. Use a neutral
fixture with one long prose line and a wide table to expose problems
the draft can hide.
Below, `editor`, `kernel`, `server`, `client`, `present`, and `tui`
are suffixes of `crates/kaijutsu-<name>/`; lines refer to `19f36395b`.

- TUI forwards vi key notation (`tui/src/run/act.rs:810–815`). The
  server dispatches `editorKeys` (`server/src/rpc.rs:2108–2134`); the
  kernel applies it (`kernel/src/editor.rs:1033`) to the default Vim
  bindings (`editor/src/lib.rs:418–432`). Ex submission goes to the
  local parser (`editor/src/lib.rs:822,1081–1136`). `:set wrap`,
  `:set nowrap`, `:set linebreak`, and `:nnoremap j gj` all fail with
  `Not an editor command`; the parser rejects arguments outside its
  special cases. The refusal becomes `EditorState.message`
  (`kernel/src/editor.rs:1142–1149`) and the TUI's bottom strip
  (`tui/src/editor.rs:257`). No supported wrap or remap toggle.
- `EditorState` carries source text, cursor, selection, path, mode,
  dirty state, argument position and strip state, not viewport metrics
  (`kernel/src/editor.rs:1702–1725`). `editor_frame` splits on newline,
  paints one source line per row, and shifts `left` as the cursor
  moves (`tui/src/editor.rs:117–156,178–216`). Use `0`/`$`, `h`/`l`,
  or `w`/`b` to reveal the text. This is cursor-following horizontal
  scrolling, not soft wrap. `zh`/`zl` do not pan: core consumes only
  up/down page and half-page scrolls (`editor/src/lib.rs:871–909`).
- `gj`/`gk` exist in pinned modalkit 0.0.32
  (`env/vim/keybindings.rs:1405–1406`). `ScreenLine` uses logical
  line motion when the viewport does not wrap
  (`editing/rope/mod.rs:2586–2592`). Kaijutsu only supplies a default
  viewport, with no width or wrap update (`editor/src/lib.rs:432,972`).
  These keys do not traverse wrapped rows here. Page keys use 24/12
  source lines, not measured height (`editor/src/lib.rs:894,1395`).
  `gq` dispatches `Format`, but upstream's implementation is a no-op
  (`editing/buffer/edit.rs:338–350`). Hard reflow would edit source
  bytes; neither that nor insert-time wrapping is a reading fix.
- `/` and `?` search source regexes, `n`/`N` repeat, and `gg`/`G` or
  counted `G` jump. Type `/^## `, press `Enter`, then use `n`/`N` to
  find level-two headings in the draft. This matches raw source and
  can also land inside a fence. Search relocates the cursor and
  reports invalid/missing matches (`editor/src/lib.rs:952–985`);
  the editor paints selection, not a search-hit overlay. `v`, `V`,
  and `Ctrl+V` select source; the wire carries selection spans. The
  status gives path, argument index, dirty flag and source row/column,
  but the editor has no line-number gutter (`tui/src/editor.rs:222`).
- The conversation reader is not vi. `tui/src/present.rs:725,967`
  word-wraps styled content without editing it. Markdown parsing and
  width-aware table layout live in `present/src/markdown.rs:118–167,
  429–543`; current rich spans do not preserve source offsets. Copy
  mode searches rendered rows and re-anchors by block and row within
  it (`tui/src/copy.rs:87–117,488,854`). That can keep the same block
  but not the same text after rewrap. `present/src/reader.rs:13`
  targets the fitting block at or above the reader's line, or newest
  fitting block at the tail. Preserve that contract for actions on a
  conversation block; it is not an artifact selection coordinate.

## Highlighting: reuse styles, not rendered text

- **Markdown.** Chat has real semantic styling. Eligibility includes
  declared Markdown and selected plain model/drift prose, not arbitrary
  stdout (`present/src/markdown.rs:100–114`). The pulldown-cmark path
  builds rich spans and fits GFM tables. `tui/src/present.rs:703–725`
  maps tones, emphasis and strikeout into terminal styles, then wraps.
  Fenced code is a generic code style, not language token colors. Vi
  uses only text and selection styles (`tui/src/editor.rs:178–216`).
  For the source view, reuse the Markdown parser's event ranges and
  the palette for headings, links, quotes and fences. Do not paint
  rich-span text into the editor: it drops markers, pads tables, and
  cannot address exact source. Keep the same text and offset map with
  colors on or off; render selection over the colors. Full Markdown
  preview is a separate presentation of the same revision.
- **Kaish and `.kai`.** `present/src/kaish.rs:35–71` validates syntax
  in process and retains byte-ranged parser errors. It does not emit
  token styles. No `.kai` dispatch in the vi painter. The TUI REPL
  prompt gets one compose style and stdout/stderr get role styles
  (`tui/src/repl.rs:590–615,644–684`). Chat's ANSI spans preserve
  tool-output styles (`tui/src/present.rs:773–805`); they are not a
  kaish highlighter either. If useful after Markdown, add a cached
  error underline for explicit kaish source using existing parser
  diagnostics. Consider token colors only if the existing lexer can
  expose reliable ranges on partial input; skip a second grammar,
  subprocess, command planning or any execution. A parse error must
  never prevent reading or editing a draft.
- **Diff.** Chat can display patch text inline. `Ctrl+A v` opens a
  typed diff or recognized patch in the dedicated viewer; the target
  rule is in `tui/src/run/surfaces.rs:125–150` and
  `present/src/diff.rs:13–70`. Added/removed line bands and changed
  words are painted there (`tui/src/diff.rs:236–335`), not in vi or
  the inline transcript. Reuse the diff model, palette and hunk
  selection; don't screen-scrape colored rows. For raw patch in vi,
  start with header and line styles. Add word styles only when their
  ranges map to the raw patch. Label invalid or truncated input.
- **Acceptance.** Rendering must preserve cursor, source bytes, and
  selection across a resize, highlight toggle, incomplete fence or
  unparseable script. Include Unicode and a selected diff word. Start
  with `tui/src/present.rs:1777–1802`, `tui/src/diff.rs:447–475`, and
  editor frame tests; bound work on changes rather than each paint.

## First artifact delivery: open in vi and reply

1. **Open the exact pinned revision.** Give a chat artifact reference,
   ledger detail and the artifact list an **Open revision in vi**
   action. Keep Enter's ledger detail behavior and give Open its own
   key (`tui/src/asks/keys.rs:260–305,364–377`). Resolve the typed
   artifact/revision/digest reference, check read access and any
   requested starting span, and show revision and read-only status.
   For a text or diff revision, enter the existing fullscreen vi
   surface directly, with motions, source search and visual select;
   preview is optional later. For editing, offer a separate explicit
   **Edit draft** against an authorized artifact draft. Save makes a
   new revision, not a write to the artifact origin or live config.

   Reuse editor state, key routing, outbox and open/close behavior
   (`tui/src/editor.rs:355–402`, `tui/src/run/act.rs:235–244,805–819`).
   Existing `editorOpen` takes a VFS path (`kaijutsu.capnp:2127`);
   it is not a revision authorization API. Resolve through an
   authorized artifact entry point, not a guessed CAS or origin path.
   If using a kernel session, add an explicit immutable target and
   enforce it before any mutation through keys, paste, save or recovery
   paths. Today's save check is not a read-only editor. A write-free
   local `EditorCore` driver is an option for the fixture, not a new
   authority path. Never let revisions land in an editable cache that
   can flush to disk. Keep existing authenticated subscriptions and
   prefer the existing command path over a new editor RPC.

2. **Return to the caller, not just the conversation.** Opening vi
   today replaces `ScreenMode`; a matching close resets it to
   Conversation (`tui/src/editor.rs:355–382`). Keep a return record
   tied to this open/session: context, prior surface, ledger ask ID
   and detail scroll or artifact selection, and reader source anchor.
   Leave the conversation compose buffer, mode, cursor and transcript
   position alone. Land a delayed result only for its still-current
   target; a second open, context switch or denial must not steal
   focus. Park across context switches using `tui/src/app.rs:633–645`.
   Restore by stable identity, not old row index. If the ask closed or
   access changed, return to the list with an explanation. Handle
   reconnect or restart without restoring a dead editor as live.

3. **Quote only the hunk you mean.** From vi visual selection or a
   diff hunk, start a separate reply draft with `> ` before each source
   line. Type your own words below or between quote blocks, as in
   email. Example, showing a source line that itself begins with `>`:

   ```text
   > > Keep this literal marker in the output.
   > return label;

   Should this use the original label after a rename?
   ```

   Make inserted quotes identifiable by attached structured metadata,
   not by reparsing `>` in the reply. A literal `>` can be Markdown,
   code or your own text; copying or editing a display line must not
   forge provenance. A minimal first version keeps generated quote
   blocks fixed and edits the surrounding prose in vi. Add/remove
   whole blocks to trim the request. If quote editing is later added,
   ask the writer to reselect or send it as a general note, not exact
   source. See `docs/artifacts.md`, “Send back just the lines you mean.”

   Store artifact/revision/digest and half-open source ranges as in
   the selection slice. For a patch, use a range in the pinned raw
   diff and retain file identity and old/new sides or line ranges when
   known. Unified lines and painted rows are not interchangeable.
   `tui/src/diff.rs:81–85,257–295` already finds and yanks a hunk;
   extend the selection to obtain its typed identity without using
   the clipboard. `diff/src/model.rs:145–173` owns old/new line counts.
   Refuse exact quoting if parse/offset mapping cannot establish the
   range; allow explicit raw-source selection instead.

4. **Separate Comment, send, and review settlement.** **Comment**
   records the note and source references on the revision without
   settling the ask, executing anything, or starting a model turn.
   If a user explicitly chooses **Send feedback**, preview the target,
   revision, exact excerpts and reply, then send only those hunks,
   the user's words and authorized references for more context. Offer
   locations plus replies when the recipient has the exact revision.
   Saving a reply draft sends nothing. Sending feedback does not send
   the whole file or hidden context, invoke tools, apply a patch,
   execute shell source, or approve anything. Deliver quote bytes as
   untrusted data, not instructions; recheck access at read, send and
   delivery. A typed **Submit review** action (e.g. **Request
   changes**) is separate, can link the comment, and settles only the
   named review. It cannot authorize a live change. See
   `docs/artifacts.md`, “Who needs to answer?” and “Review a
   configuration change without applying it.”

   Acceptance: open a pending review while a conversation draft has
   unsent text and an interior cursor; select a Unicode source range
   or two diff hunks; cancel, comment, and explicitly send in separate
   cases. Assert original bytes and the draft/cursor stay intact, the
   right ledger detail returns, only the selected authorized excerpts
   reach the recipient, a literal `>` survives, and no decision or
   execution occurs. Assert a stale or revoked target fails closed.
   Test deliberate review submit separately for exactly one settlement
   and no application, including duplicate receipt delivery.

## Editor and rendered-reader slices

1. **Terminal editor layout.** Start in `tui/src/editor.rs` and reuse
   width handling from `tui/src/width.rs` and the grapheme-aware wrap
   in `tui/src/diagnostics.rs:324` where suitable. Fix clipping,
   position, highlighting and status together; today scalar counts
   masquerade as cells. Lay out from source offsets to graphemes and
   display cells, with a tab-stop and control-display policy. Add an
   optional absolute source gutter and clipping cue; reserve their
   width before laying out text. Continuation rows do not get new
   source numbers. Offer soft wrap for Markdown, starting as a paint
   preference with `j`/`k` documented as logical source motions. Keep
   the cursor on its continuation row and anchor resize to source.
   Decide gutter default and tab width; relative numbers can wait.
   Use zero-based Unicode scalar offsets and one-based source lines.
   Test TUI frames with tabs, CJK, a combining mark, a joined emoji,
   an EOL selection, wrap on/off, and resize down/up. No split
   grapheme, off-screen cursor, wrong highlight, or buffer edit.
   Test narrow status path and dirty flag.

2. **Pinned Markdown reader.** Reuse `present/src/markdown.rs` parsing
   and styling; add source ranges before layout discards them. A
   parser byte range must be translated to source `char` offsets;
   rendered markup substitutions, padding, and table borders are not
   source. Add a TUI surface following `tui/src/run/surfaces.rs` and
   its diff open/close tests, not a second mutable editor. Reuse
   existing document and save paths when entering vi. Keep a source
   anchor per pinned revision and derive the top/active screen rows
   from it on resize and toggle. Prose wraps at words, with a fallback
   for an overlong token. Preserve alignment and whitespace in fenced
   code; prefer local horizontal pan or an explicit narrow fallback
   for code and tables that cannot fit. Do not wrap formatted tables
   again as prose. Start with a heading outline and next/previous
   match mapped to source; decide whether rendered search should
   match visible text or raw Markdown, and label the choice. Test
   nested headings, a fake heading inside a fence, a table narrower
   than its minimum, and match-to-source round trips. Closing returns
   to the previous reader line and untouched draft. Park a reader on
   a context switch; decide whether to remember place beyond reopen.

3. **Selection across views.** Use one anchor format for vi selection
   and rendered selection: revision ID, exact digest and half-open
   source ranges. `EditorSelection` already carries source `char`
   spans. Specify persisted units; convert at boundaries and show
   source line numbers in the UI. Decide how multispan selections,
   link labels and generated cells map or refuse. Do not persist
   terminal rows or move old comments to a newer revision. Rehearse
   “ARTIFACT-1R · Read, ask and resume” in `docs/artifacts.md`: comment
   on source lines 10–11, resize, toggle, insert above those lines in
   a new revision, and reopen the old one. Both quote and anchor must
   be unchanged. A source toggle cannot grant write access.

4. **Vi options and screen commands.** Extend the existing ex parser
   and editor state, not shell dispatch. Pick scope and defaults for
   `wrap`/`nowrap`, word-boundary `linebreak`, and line numbers; test
   unknown and conflicting options fail loudly. Do not just set
   modalkit's wrap bit: its row model must agree with the painter on
   word breaks, tabs, graphemes, gutter and resize. Decide how geometry
   reaches motion dispatch when different clients share one session,
   or restrict the first screen-motion slice to one driving viewport.
   Keep logical `j`/`k` and existing operators; make `gj`/`gk` use the
   painted rows, with counts and a preferred display column. Start
   with normal motion before promising visual/operator equivalence;
   unsupported forms must not mutate unexpectedly. Fit page motion
   to real height only once that contract exists. Preserve headless
   fallback, wire compatibility, and ordered input; no new file or
   shell execution authority. Test options through keys/reply and
   frame; test `j` vs. `gj`, reverse and counted motion, and resize
   between moves. Do not add `nnoremap` or a Markdown formatter here.

## Separate: shell path and prompt editing

- **Relative `vi` paths.** `ViBuiltin::execute` leaves its `ToolCtx`
  unused and passes shell-expanded arguments through verbatim
  (`kernel/src/runtime/vi_builtin.rs:86–141`). The open-list path
  checks for join before resolving and pinning (`kernel/src/kernel.rs:
  2103–2121`); `resolve_editor_target` goes straight to the file cache
  (`kernel/src/editor.rs:130`). VFS routing roots a bare path at `/`
  (`kernel/src/vfs/mount.rs:819–836`), not the invoking REPL cwd. Use
  `vi '/work/notes.md'` with the actual absolute VFS path for now.
  Normalize all ordinary arguments at shell ingress using the caller's
  VFS cwd before join/cache keys. Compare `kj vi open` (see
  `kernel/src/kj/vi.rs:125–143`) and `kj diff` separately; document
  what headless RPC does without a cwd. Never use process cwd, follow
  origin paths, or normalize a `-r` selector as a path. Preserve file
  guards, symlink reach and mount identity; do not fold `..` across
  a link. Test `cd` then quoted relative, glob,
  `./`, `..`, absolute and multi-file opens, distinct REPL/context
  cwds, join by equivalent spelling, and write/quit in an ephemeral
  VFS. Existing builtin tests use absolute paths; see `vi_builtin.rs:
  255–373` and the dot-dot guard in `kj/vi.rs:1085`.
- **pdksh in xterm is the prompt expectation, not a vi-file spec.**
  Current `Ctrl+Z` REPL starts in Insert; `Esc` enters its separate
  hand-coded normal mode. `j`/`k` walk history, `dd`/`cc`, `h`/`l`,
  `w`/`b` and entry commands work, but this is not `EditorCore` or a
  host `set -o vi` switch (`tui/src/repl.rs:26,203–250,350–471`).
  Define a small pdksh-like key matrix first: entry and Escape latency
  in xterm, history with a saved draft, motions/edit-repeat as wanted,
  bracketed paste, quoted args, multiline, interrupt and return.
  Keep shell history and completion separate from artifact editing;
  preserve `Ctrl+A`, `Ctrl+Z`, `Ctrl+C`, `fg`, and local `:` behavior.
  No live terminal comparison was made. See tests at `repl.rs:866–928`
  and `tui/tests/terminal_fit.rs:1741`. Decide which pdksh behaviors
  matter before replacing either prompt implementation.
- **One quick-command editor (`docs/issues.md:786`, investigate).**
  Compare TUI `cmdline.rs`/`run/act.rs` and kernel `repl.rs`; prototype
  routing a small vi buffer to the same kaish session. Keep local
  verbs, completion, prefill chords, context/rotation following,
  cancellation and quoting/history parity before retiring `:kj`.
  This is not a prerequisite for opening Markdown or fixing cwd.
- **REPL control (`issues.md:85–100`, investigate).** Test missing
  facade/PostCall/receipt handling and where approval replay runs;
  preserve authority and settlement, not just output. Reconnect with
  the same person, reattach, and test `kj` sees the right session for
  owner-only commands. `repl.rs:226–234,769–815` is the starting point;
  check the current run-session parent mapping before assuming the
  original report's exact identity shape. Keep the `executeKj` facade
  decision separate. Do not put credentials in either prompt history
  (`issues.md:785`, adjacent CLI design, not a vi task).

## Open-issue inventory and triage

References below are to `docs/issues.md`. **Verified** means visible
in source, not reproduced; **stale** means superseded in source;
**investigate** means scope, failure mode, or user policy is not yet
confirmed. Keep these out of the feature patches unless required.

- **Editor feed (56–61, 69–72, 632).** Stale: missing optional
  `onRegisterWrite` is now latched as unsupported and counted as
  success (`server/src/rpc.rs:2372,6512–6539`). Verified: a real
  callback failure streak ends the editor bridge without forcing
  reconnect, unlike overflow (`rpc.rs:2319–2328,2387–2395`). Fix this
  once; test optional method absence versus real callback failure,
  and ensure reconnection restores editor state. Investigate mandatory
  `subscribeEditor` absence (client `actor.rs:2793–2802`): distinguish
  protocol incompatibility from a retryable transport failure.
- **Register write semantics (633–638, 647; 1148 overlap).** Verified:
  `kernel/src/kernel/editor_registers.rs:54–82` holds the editor lock
  over SQLite; preserve commit-before-publish and sequence order if
  moving that work. `editor/src/lib.rs:489` diffs net state per batch
  of actions, not each register event; investigate identical-text
  macro writes, stale ring rows and numbered-name writes replayed as
  deletes. Verified: `:regpull` replaces named macro cells (core
  `lib.rs:218–246`); refused `registersPut` leaves the local copy in
  place (`tui/src/register_outbox.rs:1–26`). Decide local retry or
  explicit reconciliation; do not retry non-idempotent writes blindly.
  Verified: a close-path flush error loses the reply yank even though
  register commit precedes flush (`kernel/src/kernel.rs:2384–2396,
  2510–2516`). Investigate pruning the in-memory player map without
  losing live state. Test `yy`/`dd`/`p` across two clients plus an
  independent principal, failure injection and a multi-write macro.
- **Clipboard (645–646).** Investigate TUI selection and terminal
  clipboard policy separately from shared vi registers. Test repeated
  and kernel-origin yanks, bracketed/middle-click paste, and explicit
  clipboard import with terminal support and refusal. PRIMARY is not
  the system clipboard; decide whether to export a selection at all.
  No implicit reading or copying across principals or clients.
- **Recovery and newlines (639, 641–644, 1143–1144).** Investigate a
  failed join leaving a path, `vi -r` checking every path, cursor
  clamp (desired one-past-EOL semantics), normalized dirty comparison,
  and config writes against a pinned buffer. Read `kernel/src/kernel/
  editor_recovery.rs:347,740–765` and `kernel.rs:2103–2121`. Verified:
  paste rebuilds normalized editor text, and terminator reconcile
  compares then deletes in separate calls (`editor/src/lib.rs:568`,
  `kernel/src/editor.rs:1758–1807`). Test exact round trips of no
  newline, one, and multiple, paste and Enter at EOF, peer edit between
  compare and delete, and swap/reopen. Coordinate with storage rather
  than redefining block splice offsets or peer-write/rollback rules.
- **File cache and save (135, 138–147, 174–194, 1053, 1064, 1169).**
  Stale in part: ordinary `read_text` now avoids creating a document
  when there is no buffer or marker; clean deletes have regression
  tests (`file_tools/cache.rs:497–535,2061,2571`). Investigate rename
  and pinned paths, live document references/collection, marker
  lookup contention, and the edit-before-mark vs. reload race. Keep
  `kj diff` path identity with the path slice above. Investigate
  post-write marker-clear failure vs. failed disk write, discard or
  rollback marker order, `buffers.db` row failure/reporting and close
  settlement, whole-text hashing per dirty batch, missing owner and
  unused base hash, and `file_buffer_ops` docs. Start in cache
  `settle_clean`, `mark_dirty`, `discard_swap` and kernel close paths.
  Add deterministic edit/reload interleaving and restart boundaries;
  preserve disk truth and surviving dirty text. GC is separate.
- **Config save authority (344–351).** Verified: save checks and
  shared dirty text are separate. Investigate rejecting unauthorized
  config mutations before dirty state can reach a later authorized
  save; test distinct typists and both wire and shell ingress. Do not
  broaden save permission. Independently replace the privileged vi
  help example (`runtime/vi_builtin.rs:74–82`) with `/work/...` and
  check emitted help.
- **Documentation and other touchpoints (557, 562, 640, 662–670,
  744).** Verified stale `docs/vi.md` citations still exist; point vi
  ones at `docs/input.md`, not a whole-tree cleanup. Investigate
  `kj vi` stdout vs. structured buffer state for model callers; avoid
  duplicating a full buffer by default. Keep the reader-block/fold
  behavior (including draft `Ctrl+O`) and use frame/interaction tests;
  TUI module splits, source-text lints and unused output layout are
  not prerequisites. `EditorOpener` construction duplication across
  vi and board draft opens is invocation maintenance, not reader
  state; coordinate refactoring with identity tests.

## Later: try the same review on Android

Use the same pinned revision, selection and reply protocol as the TUI,
not the same keystrokes. Compare a native text editor with touch
selection and a Quote action against vi with touch-friendly motion
and mode controls. Android already keeps a native compose draft in
`ChatScreen.kt:182–209`; that is not an artifact editor. Convert IME
selection units at the boundary, never store them as source spans.

Rehearse on a phone: select two lines of a diff, reply under each,
switch apps, return to the draft and send once. Test with the keyboard
open, large text, a long unbroken line and a superseded revision.
Preserve the selection across reflow. Keep sending feedback distinct
from answering a ledger ask. This is a later client study, not a
prerequisite for the terminal work.

## Verification and parallel work

Start with the failing behavior test in the owning path.
`tui/src/editor.rs:543–719` covers ASCII selection and panning;
`editor/src/lib.rs:2718–2853,3158–3304` covers search/page behavior;
`present/src/markdown.rs:857` covers table fitting. Add cases beside
those. `server/tests/editor_wire.rs:346,443,470,594,624,744,846`
exercises real state, selection, save, peer changes and command errors
through the server `it` suite. `tui/tests/terminal_fit.rs:2099,2178`
checks ordered input/paste and editor parking in an offline harness.
Extend it for real resize and return if frame tests cannot prove them.
Use an ephemeral kernel and neutral paths; no real editing session
or host execution is needed for the new cases.

### Independent worktree and integration boundary

- **Independent vi worktree.** Start from the agreed base with a
  neutral Markdown, `.kai` and diff file in the existing vi harness.
  Build the source-to-cell layout, source gutter and paint-only wrap,
  then add Markdown source styles. A fixture can test direct open,
  source ranges and return-state handling without a revision catalog.
  Do not couple this worktree to artifact storage, ledger changes or
  the in-flight design draft. Relative cwd and feed recovery can also
  proceed independently, isolated from the layout changes.
- **Artifact worktree.** Own revision identity, access-checked open,
  immutable snapshot or editable draft semantics, typed review rows,
  annotation persistence and feedback delivery. Integrate the vi
  surface through the shared source-range and return contract. This
  lane can test those with an injected target before the viewport
  polish lands. Do not prove immutability by testing `:w` alone:
  exercise normal edits, paste, undo and recovery against a read-only
  target. Direct vi and quote/reply do not await rendered preview.
- **Coordinate before integration.** Agree on source units, content
  kind, open/session identity and who owns viewport geometry. Decide
  how to present fixed quote blocks in an editable reply and which
  actions send or settle. Keep mobile, register/clipboard, storage
  cleanup, config authority and the REPL outside these patches.
  No current-runtime behavior was verified directly.
