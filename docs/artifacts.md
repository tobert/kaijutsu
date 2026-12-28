# Artifacts: share a draft, review a revision

Design proposal. The screens, artifact commands and references below
are examples. Start with an isolated store and shareable test files.
[Private drafts need more than a private catalog](#protect-the-bytes).

## What it feels like to use

### Read a report when you have a minute

You ask a coder to try the new client and tell you where it gets
stuck. You're in the middle of something else when the report arrives.
The entire chat reply fits on one line:

```text
@1 · First launch: the editor lost my working directory  [Open]
```

That's the subject the coder wrote, not a filename. The supervisor
sees the same line in the work list. When the coder revises the report,
the subject stays recognizable and a second line tells you what's new:

```text
@2 · First launch: the editor lost my working directory  [Open]
     Added steps to reproduce it after switching contexts.
```

Open the report straight into `vi` from the TUI. Read with familiar
motions, search, jump to a heading or select a passage to answer.
If you want the rendered table or diagram, toggle the preview and
come back to the same place. Close it and your half-typed chat reply
is still there.

The coder wrote ordinary Markdown. Neither of you had to make a web
page, choose a project directory or paste the report into chat. Nobody
is waiting for an approval. Keep it if it turns out to be useful.

### Find the test behind a report

Six weeks later, another coder opens the revision you kept. They want
to know why the report says the bug only happens in a second shell.

```text
First launch @2 · saved 14 Mar 2026 10:26 UTC · coder
editor · 9d9b3c0b@abc12345#27                  [Show in context]
```

**Show in context** lands on the tool call that saved revision 2.
Scroll back to the failing test and the question that prompted it.
Scroll forward to the fix. The original context is archived. Reading
it neither wakes the coder nor loads the exchange into a model.

Zoom out to the [dashboard timeline] to see who received the report
and which patch cited it. Go back to the same line in revision 2.
Sharing the report alone gives nobody access to that conversation.

### Share this draft or keep someone in the loop

The tester needs your reproduction steps. The other author will also
need your corrections. Choose what each of them can read:

```text
First launch @2                                  [Share]
  tester         This revision only
  coauthor       Follow this work · @2 and future revisions
```

After you save @3, the tester's link still opens @2. Their list says
**Shared with me · @2**. It doesn't hint at @3. The coauthor's list
now opens @3. Both can still cite the same test against @2. Neither
can edit the report or read its source conversation just by following.

### Ask me before you go any further

The supervisor has a plan for trying two clients. It needs your call
on the order. You're reading a different conversation when a review
appears in the ledger:

```text
1 review waiting · supervisor → you

Client trials @3                         [Open]  [Diff from @2]
Should we try the headset before the desktop?
Waiting: schedule client trials.  Continuing: build both clients.

[Accept plan]  [Request changes]  [Later]
```

Choose **Later** and the card folds away. The count stays visible.
The supervisor can end its turn. You don't have to keep it company.

Open the plan, select two lines and reply:

```text
Client trials @3 · lines 10–11
> Try the headset first. Use the desktop to check the result.

Run the desktop first so we have a reference for the headset.
[Comment]  [Request changes]
```

**Comment** leaves a note. **Request changes** answers the review and
returns the plan to its author. When revision 4 arrives, open the diff.
Your note still points to the original two lines, even if the new plan
starts with three more paragraphs.

Accept revision 4. The supervisor receives a short receipt, not another
copy of the plan. It can continue scheduling within its existing remit.

### Review a configuration change without applying it

You ask Steward to investigate a model's output limit. It shows what
it found and a proposed change. You correct the proposal in `vi`.
Saving creates a revision. Nothing about the running service changes.

If you want to make the change, the ledger shows a separate action:

```text
CHANGE LIVE CONFIGURATION · person required
Model: local/small                 Proposal: model limits @2
Max output tokens: 4096 → 8192

[Inspect exact change]  [Apply this change]  [Cancel]
```

If the value has changed since you reviewed it, you see the new value
and get another choice. Reading a stack of reports cannot accidentally
apply the next configuration change.

### Hand a patch to another machine

A coder sends `artifact:fix@2` to a reviewer working on a build host.
The reviewer sees the patch name, size, author and expected base. They
choose a destination and fetch those exact bytes. The test report cites
`fix@2` even if the coder has moved on to `fix@3`. The patch never
passes through a model prompt on its way to the build host.

### Send back just the lines you mean

You open the patch in `vi`, select two lines and choose **Reply**.
An editable reply buffer opens with a quote, like an email. Put the
cursor under the line you want to talk about and type:

```text
fix @2 · editor.rs · new lines 37–38
> + let path = resolve(path);
Whose working directory does this use?

> + open(path)
Please try it from a second shell too.

[Send feedback]  [Keep draft]  [Discard]
```

Send both comments together. The coder gets two short hunks with your
words and a way to open more context. The plus signs and quote marks
are for reading. Your questions never become lines in the patch.

### Find the sound you remember

You search for “metallic hit” and get a match inside a recording.
The reader opens at the passage that matched. You can see why it came
up and who heard what:

```text
Bell @2 · frames 0–23999                          [Listen]

Local model · original     Short metallic hit with a long tail.
Other model · excerpt      Bell attack, then a noisy descent.
Musician    · selection    Keep this attack for the transition.
```

These are illustrative notes. You can pin the musician's description
without overwriting the others. A link to `artifact:bell` opens the
latest take. The note opens the passage on `artifact:bell@2`.

## Rules and boundaries

### What stays the same when the content changes?

An artifact is a small envelope around text or media. The artifact ID
names the work. A revision names one state of it. A digest identifies
the bytes in the content-addressed store (CAS).

```text
artifact:plan       → current revision → @3 → digest C
artifact:plan@2     →                    @2 → digest B
artifact:plan@1     →                    @1 → digest A
```

Copy `artifact:<id>` to follow the work or `artifact:<id>@<number>`
to cite a revision. `plan` stands for a stable ID in these examples.
`First launch @2` and `@2` are display labels, not addresses. A
filename or subject can change. Don't resolve either as an ID.

- **Follow or cite.** Resolve a moving reference only for a reader
  with access to the current work. Never substitute the last revision
  they saw. Use an exact reference for review, a test, a citation or
  a selection. Naming a revision doesn't keep its bytes.
- **Update.** Name the revision you edited. If someone else saved first,
  keep your draft and offer a comparison. Apply a set of edits together
  or not at all. Retrying a save must not create another revision.
- **Restore.** Restoring revision 1 creates revision 4 pointing at A.
  Editing only the description can also reuse the bytes. An independent
  excerpt gets its own artifact with a `derived-from` link.
- **Keep separate uses separate.** Two libraries can contain identical
  bytes under different names, paths and licenses. Share the storage,
  not the audience, notes or rights.

### Give it a subject

Ask the writer for one line a person or supervisor can recognize in a
list. Aim for a short phrase, usually under 60 display columns. Show
it on links, review cards, in the roster and in search. Keep the
filename separate. A longer abstract is optional.

On update, carry the subject forward unless the writer changes it.
Ask for one short **what changed** line when sending a revision back
for review. Keep both with that revision. An old receipt still shows
what the reviewer saw. A new subject alone never answers an ask.

Prefer the writer's words, then an explicit title from the origin or
the first Markdown heading. Otherwise show a filename or media kind.
If a summary is already available or the author requests one, offer a
labelled suggestion. Never silently replace authored text or call a
model to populate a list. Apply the same access rules to these lines
as to the document. The actual review question stays on the ask.

### Where did this revision come from?

Keep one way back to the save, even for a restore or a title change
that reuses earlier bytes. A retry returns the original time and link.
Show the date, time, zone and author in revision details. Leave the
one-line subject alone. The link locates a block, not a frozen copy
of the conversation. Mark later edits when showing the source.

A save tells you where to start looking. It doesn't tell you which
inputs mattered. Let the writer cite specific blocks, operations or
revisions as evidence. Keep those links distinct from the save. Two
nearby messages need not be related.

Check access before showing a context name, block ID or excerpt. When
only the context is known, offer **Open context** without guessing a
block. If a known block is gone, say **unavailable**. Never jump to
the newest message, a copy in a fork or a successor context instead.

### Who needs to answer?

The author chooses one of three interactions:

- **Share:** send a link to someone who can read it. No ask or wait.
- **Invite feedback:** comments are welcome. A directed reply can notify
  the author. Work continues.
- **Require review:** name the reviewer, the question and the step that
  waits. Show the revision and reviewer before opening the [ledger]
  ask. Notify once. Only that step depends on the answer.

The ledger owns the ask and decision. Use a [board topic] for discussion
when its audience is appropriate, and drift for directed attention.
Neither an ordinary comment nor a message saying `[Approved] plan.md`
counts as a decision. There is no separate artifact inbox.

Choose **Acknowledge** for a report, **Accept plan** or **Request
changes** for a plan. Opening, editing, deferring or closing a document
does not answer the ask. No remembered rule, guardian or bulk allow can.

**Proposed reviewer rule:** start with a named person. Only that
person can answer. A later option could name an eligible model
reviewer explicitly. Never turn a request for a person's judgment
into a model review. Check the existing review route and access before
offering a name. Naming someone grants no authority. To change the
reviewer, withdraw and ask again. Keep both records.

An answer belongs to one revision. If a save wins the race with an
answer, mark the pending review superseded. Show the diff and ask again
only if the author still needs a decision. If the answer wins, keep it
on the old revision. Never transfer it to the new one.

**Accepting a document never executes it.** Gate the actual operation
separately. Show its target, exact change and expected base. Recheck the
base and authority when applying it. Give consequential actions a
different confirmation gesture from routine review.

### Who can read it, and for how long?

Create privately by default. Only the owner can widen the audience.
Show who gains access before sending. Default to **This revision
only**. Offer **Follow this work** separately, from the displayed
revision forward. Neither grants earlier history, edit rights or
access to the conversation. A reference alone grants nothing.
Rotation changes none of these choices.

A scratch draft keeps the current and previous payloads while the
draft lives. Show its expiry before saving. The first isolated trial
keeps drafts until the test store is discarded. Set a lifetime policy
before using a shared store. **Keep** retains one chosen revision
independently of the scratch window. **Release** drops that reason
alone. Show other reasons, such as an open review. An ordinary link
isn't one. Show **expired** or **unavailable** instead of opening
something else.

An open review pins its exact bytes until the ask closes. Withdrawal,
expiry, erasure or loss of required access closes an unanswered ask
without advancing the blocked step. No pin overrides erasure or grants
access. Erasing one use of shared bytes must not break another.

Treat filenames, imported metadata and generated text as data. Do not
execute an attachment, fetch an external embed or export private content
for indexing or analysis just because someone opened the document.

## How we'll build it

The first end-to-end trial is the short plan above. A person can read
it, request a change and answer a revised draft while the author is
idle. Prove storage and conflict handling first. Then open the exact
revision in `vi`, answer through the ledger and recover the receipt.
Extend the existing client protocol for that card. Search and rendered
preview can wait.

### Protect the bytes

**Today:** [stored objects] have a per-character read switch. It
doesn't distinguish two artifacts. A private catalog row can't stop
someone with CAS access from listing or reading the object directly.
`kj cas put` and `rm` require `operator`. Neither is an appropriate
way to let a worker save a draft.

**First trial:** use an isolated test kernel, fresh CAS, synthetic
files and separate input and output roots. Check the earlier, unmerged
artifact CLI rehearsal for reusable path checks, exact filters and
broker tests. Its test binding and operator checks aren't a worker
publication policy. Keep the trial off by default and away from real
libraries.

**Before private use:** require a permitted use of the bytes on every
read path. Check the revision, reader and requested operation, not
just possession of a hash. Keep the character's CAS restriction as a
ceiling. Cover raw CAS commands, listings and logs, block media,
`/v/cas`, SFTP, RPC, previews, cached copies, exports and search.
If a route can't establish access, don't serve private objects there.
Filter before showing counts or metadata. Invalidate cached access
on revocation. Don't claim to recall copies already exported.

Allow a worker to submit a draft only from an authorized source.
Bind file access to the caller and workspace. Check input and output
separately and recheck authority at commit. Don't grant `operator`,
accept an arbitrary host path or treat an import label as authority.
These checks govern the instrument, not programs sharing a Unix user.

### ARTIFACT-1 · Store and revise

Keep payloads in CAS. Put the authoritative catalog in `KernelDb`.
Listing drafts, filtering by author and displaying review cards should
require neither reading the payloads nor calling a model.

- **Artifact:** stable ID, owning character, lifetime and current
  revision. Record the saving performer as author. Keep the requester
  and originating context separate. A context label isn't an owner.
- **Access:** recipient, right, exact revision or starting revision
  for a follow, grantor and revocation. Identify a worker by actor
  instance, not just the character shared by several workers. Check
  the active caller and scope even for the owning character. Record
  actual delivery separately. A grant doesn't prove delivery or use.
- **Retention:** one row per reason to keep a revision's bytes. Name
  the revision, digest, reason and its owner, such as an ask ID. An
  expired payload can still have a revision record where permitted.
- **Revision:** artifact ID, revision number, previous revision, digest,
  size, observed media type, kind, subject, optional abstract and change
  note, tags, author and kernel save time (Unix milliseconds). Record
  who supplied each display line (writer, source or summarizer). Keep
  the record immutable.
- **Origin:** for each revision, record the actor, context, saving
  block, turn and operation when known. Keep source capture time
  separate from save time. For imports, record the source label,
  enrolled execution identity, workspace generation, relative path,
  original filename and batch when available. Distinguish observed
  facts from supplied labels. A path records history, not authority.
- **Annotation:** ID, author, revision, exact input digest, selection,
  text or typed observation and supporting references. Link corrections
  and retractions to the earlier record.
- **Collection:** ordered membership and relative library paths. A batch
  receipt records import work. The collection survives later imports.

Use `Invocation::request_origin_tool_call()` for a bound model call.
Otherwise a shell receipt may identify the command block. Verify the
link against the kernel's record. An editor save or an import may have
no such block. Don't manufacture one or accept a writer's citation as
proof of a save.

Store the full `BlockId` (context, principal, sequence). The short
`9d9b3c0b@abc12345#27` is for display. **Copy block ID** uses
`BlockId::to_key()` (`context_hex_principal_hex_seq`), so an authorized
reader can use `kj block read '<block-id>'` after a label moves.

Index both directions: revision to origin and block to revisions. One
command can import many files. Keep explicit citations as typed links
from a revision to each input, not copies of the surrounding chat.
Follow the context's block order to find neighbors. The sequence is
local to a principal in that context. The operation log can compact;
its sequence is not a durable address.

Index revisions by artifact and digest, and observations by revision and
person or model. Keep kind, media type, tags, time and collection easy
to filter. Version optional typed facts such as `audio.sample_rate_hz`,
`audio.channels` and `audio.frames`.

Today the CAS sidecar in `kaijutsu-cas/src/metadata.rs` holds MIME type
and size. `FileStore::inspect` reports a store path, not a source path.
Keep private paths and observations out of the shared sidecar.

**First commands.** Start with `kj artifact put`, `get`, `info`,
`list` with exact filters, `update`, `history` and `restore`. Return
both references, digest, save time and authorized origin in the save
receipt. Use the same fields in `--json`. Add `share`, `revoke`,
`keep` and `release` before a shared trial. Keep erasure separate
from releasing a pin. Preserve the existing `kj cas` interface.

**Save once.** Stage the bytes first, outside any public listing or
read path. In one transaction, check authority and the expected base,
record the revision, origin, citations and retention reasons, advance
the current pointer and save the receipt. Bind a retry key to the
caller, operation and exact request. Check for a replay before testing
the base. On an exact retry, return the original receipt subject to
current access. Refuse a different request with the same key. Publish
a change only after a new commit.

**Protect every use.** Move the scratch window in the save transaction.
Add and remove a review pin with the ask that owns it. Refuse
`kj cas rm` while a retention reason applies. Coordinate removal with
publication so a save can't commit a missing object. On failure or
restart, reconcile staged objects. Report orphans without deleting
them. Before automatic collection, account for other uses including
blocks, media and council evidence. An unknown use stops deletion.

**First test:** create @1. Race two updates from @1. One creates @2;
the loser gets a conflict and keeps its draft. Retry the winner and
check the same revision, save time and block. Restore @1 as @3 with
its original digest. Refuse removal of retained bytes.

**Before sharing:** save from two contexts in the same millisecond.
Rotate the writer, compact the log and reopen each original save.
Give one reader @2, another a follow from @2 and a third no access.
Check @3, its subject, the origin and direct CAS reads separately.
Repeat with a second use of the same bytes, then revoke and erase the
first. The other use must still work without revealing the first.

### ARTIFACT-1R · Read, ask and resume

**Open directly.** Give the ledger and chat the same open action.
Start `vi` on an immutable snapshot. Reject writes at the target,
including paste, undo, save and recovery. Don't open the source path
or put the revision in a file cache that can flush to disk. Save the
caller's place and return there on close. See the [vi sweep].

**Edit separately.** For **Edit draft**, check write access and make
an editable copy based on the named revision. Reuse the board editor's
scratch document and save callback. A save proposes a new revision.
A reply has its own draft and never writes to the source. Neither
opening a review nor saving a draft answers it.

**Read Markdown first.** Start with soft wrapping, source line numbers,
headings, quotes, inline code and fences. Keep the source unmodified.
Reuse existing Markdown styles where they map to real source spans.
Use the diff viewer's line and word highlights for patches. Keep kaish
usable as source without requiring a new syntax engine. An optional
rendered view can add outline, tables and diagrams. Keep the source
position on resize or toggle and restore the prior draft on close.

**Reply in hunks.** Keep quote ranges separate from the `>` display.
Bind each to the revision, digest and half-open source range. Count
Unicode scalar values from zero in the original text. Display source
line numbers from one. For a diff also keep the file and old or new
side. Preserve literal `>` in code and Markdown. For sound use a
half-open frame range and channels. Never anchor to screen rows.

A saved comment stays on its original span. In a new reply, keep
inserted quotes fixed and let the reviewer edit around them. If a
new quote can't be tied to exact source, ask the reviewer to select
again or send a general note. Never move an old comment to fit.

**Comment** records a note. **Send feedback** previews the recipient
and sends a directed drift with the comments, selected lines and a
reference for more. Offer just locations and replies when the reader
already has the revision. Recheck access when sending and delivering.
Treat quotes as data. Neither action settles a review.

Use a shared revision and selection format, not shared keystrokes.
A later Android trial can compare a native editor with a touch-friendly
vi view. Both should be able to select, quote and reply without a
hardware keyboard.

**Extend the ledger.** Add an artifact review origin and typed
revision reference to the existing ledger schema and client views.
Today's `AskSummary` can't identify the revision. Show the question,
blocked step and permitted responses in the detail. Check access to
both revisions before offering a diff. A client that doesn't know
this kind of ask must not answer it as a generic command approval.

Reuse the ledger's claim and notification paths, not the effect of
releasing a held board post. Reject generic allow, remembered rules,
takeover and bulk decisions for these asks in the kernel as well as
the UI. A separate action such as applying live configuration keeps
its own gate and person-only check.

1. **Request.** Resolve an exact revision and check both parties'
   access. Bind the retry key to this request. Use the ledger's
   `create_approval_ask_recorded` callback to commit the review and
   pin with the ask. Record the ask ID, artifact, revision, digest,
   intent, question, blocked step, requester, context, reviewer and
   return route. Mark person-only asks in `approval_person_asks`.
   Notify after commit. A retry doesn't send a second invitation.
2. **Answer or supersede.** Serialize settlement with revision saves.
   Recheck the named reviewer, access, open ask and exact revision.
   Commit the typed answer, optional feedback reference, pin release
   and receipt together. A save that wins abandons the old open ask
   in its own transaction, recording **superseded** and the replacing
   revision. Show that reason only where permitted. It is neither a
   rejection nor an answer. A new review needs a new request.
3. **Return.** Deliver the receipt once per ask ID. Name the decision
   and the revision. A change request goes back to the author. A
   closed ask without an answer never advances the blocked step.
   No review settlement runs a program.

**Wait or pick up later.** Today `kj wait --ask '<id>' --timeout 180`
checks the stored decision in the target context. `--timeout 0` checks
once. A timeout ends the wait, not the ask. The result isn't an
operation receipt. Start the trial with that same-context check.

Durable pickup is a separate test. Preserve open reviews and pins
across restart. Reconcile them before the ledger abandons unresolved
work. At rotation, verify the returning actor, ownership of this work
and access to the answer. Preserve the original context on the ask.
If the route can't be verified, don't redirect the receipt. If the
client disconnects or no wake is authorized, keep it for pickup by
ask ID. A decision doesn't itself authorize another model turn.
Use the [wait and yield design] for any later wake, not a second
scheduler. A ledger answer isn't a tracked assignment reply.

**Prove it:** use a real test kernel and client. Defer a review,
switch contexts, annotate lines 10–11 and insert text above them in a
new revision. Check the old selection and superseded ask. Request a
review of the new revision. Try a generic approval and an answer from
a namesake. Neither settles it. Race two valid answers and a save.
Check the winning receipt and pin release.

Answer before a wait, after a timeout and across restart or rotation.
Test pickup without a wake and duplicate delivery with one authorized
wake. Check that at most one continuation runs. Withdraw an ask and
revoke access in separate tests. No live configuration changes in any
of these cases.

### ARTIFACT-2 · Exchange across execution environments

Attach references to drifts, board posts and operation results. Show an
authorized manifest. Transfer bytes with SFTP and CAS caching. Verify
the digest before writing to a destination the recipient chose. Refuse
traversal, link escapes and overwrites by default. Do not restore
executable bits automatically.

Today `kj cas put` and `get --out` use kernel-host paths. Bind remote
publication to the intended workspace rather than granting operator to
workers. Rehearse patch → remote test → report with no file bytes in
model context. Document verified operations in an `artifacts` skill.

### ARTIFACT-3 · Import a collection and keep the observations

1. Dry-run a registered read-only root. Bound traversal, reject symlink
   escapes and report paths, counts, bytes, formats and duplicates.
2. Stream originals into CAS with bounded concurrency. Keep the original
   encoding and sample rate. Record per-file errors and changes during
   reads. Make previews separately.
3. Checkpoint by source, collection and relative path. On retry, skip
   unchanged entries, keep aliases, revise changed files and report
   missing ones without deleting them. Recover a crash between storing
   bytes and recording membership.
4. Extract deterministic facts first. Queue analysis separately. Record
   provider, model revision, task, prompt version, excerpt recipe, input
   digest, output schema, operation and time. Distinguish hearing audio
   from reading a transcript or summarizing another observation.
5. Deduplicate retries by authorized input, selection, recipe, model and
   run ID. Keep intentional new runs separate. Require opt-in for local
   analysis and explicit export permission and a budget for commercial
   analysis. Keep inference and indexing off the real-time audio thread.

**Prove it:** import identical bytes under two paths, different bytes
with the same basename, a malformed file and a changed file. Interrupt
and resume. Verify aliases, revisions, errors and zero model calls. Add
two fixture reports and a human correction. Retract one without losing
the others.

### ARTIFACT-4 · Find the work again

Start with exact filters and text search. Default to current revisions.
A hit names the matching description, source and revision. Open the
matching passage, not the newest version. Allow filtering by human,
local or external observations. A preferred description need not hide
disagreement.

Treat semantic search as a rebuildable view. `kaijutsu-index` maps a
context ID to a vector slot today. Extend it with typed sources for
revision text, metadata and individual annotations or regions. Do not
invent a chat context per file. Track the revision, selection, input
digest and embedding model so only affected entries need rebuilding.

Index after commit and reconcile missed changes. Check access, retention
and retraction against authoritative records before returning a hit,
snippet or count. Remove obsolete entries. A stale index must not expose
a withdrawn observation. A failed index update must not lose a save or
prevent opening a document by ID.

[ledger]: approval-identity.md
[board topic]: board.md
[dashboard timeline]: dashboard.md
[stored objects]: operating.md#stored-objects
[vi sweep]: vi-sweep.md#first-artifact-delivery-open-in-vi-and-reply
[wait and yield design]: dashboard.md#start-with-one-wait-and-one-wake
