# Artifacts: share a draft, review a revision

Design proposal (zero code built yet; tracked in [issues.md](issues.md)). Start
with an isolated test store and shareable synthetic files. Private drafts
require byte-level read authorization on every route before shared use.

## Core model & addressing

An **artifact** is a small envelope around text or media stored in CAS, with
its authoritative catalog in `KernelDb`:

- **`artifact:<id>`** resolves to the current revision (only for readers with
  current access; never substitute an older revision silently).
- **`artifact:<id>@<n>`** pins one immutable revision and digest (use exact
  references for reviews, tests, citations, and hunk quotes).
- **Restore & updates:** Updating requires the base revision (conflict keeps
  the draft and offers diff). Retries are idempotent by caller + operation +
  request key. Restoring `@1` writes a new `@4` reusing the original bytes.
- **Metadata:** Short writer-supplied subject (< 60 display cols, kept distinct
  from filename), optional abstract/change note, immutable origin (`BlockId::to_key()`,
  actor, context, turn/operation, import facts), and typed annotations.
- **Interactions:** **Share** (link, no ask), **Invite feedback** (comments /
  directed reply, no wait), **Require review** (opens a ledger ask naming exact
  revision, question, blocked step, and named reviewer). **Accepting a document
  never executes it** — live config changes remain separate person-only gates.
- **Access & retention:** Private by default. Share modes: **This revision only**
  or **Follow this work** (forward only; never exposes prior history or source
  conversation). Retention pins (`ask_id`, explicit **Keep**) prevent `kj cas rm`
  until every reason clears; erasing one use never breaks another sharing the
  same digest.

## Protecting the bytes

Today [stored objects](operating.md#stored-objects) use one per-character
`reads_cas` switch; a private catalog row alone cannot protect raw CAS reads.
Before private use, enforce `(revision, reader, operation)` across raw CAS,
listings/logs, block media, `/v/cas`, SFTP, RPC, previews, caches, exports, and
search. Never grant `operator` to let workers save drafts.

## Vi review contract (open immutable revision, quote hunk, reply)

Folded from the retired vi sweep (`ARTIFACT-1R`):

1. **Open immutable revision in `vi`:** Enforce read-only before any mutation
   (keys, paste, undo, save, recovery). Never load revisions into an editable
   file cache that can flush to disk. **Edit draft** explicitly copies into a
   scratch document whose save proposes a new revision.
2. **Return stack:** Track prior surface (`ScreenMode`, ledger ask ID, scroll,
   reader anchor) without clobbering the conversation compose buffer; restore by
   stable identity after reconnect/switch (never steal focus from a newer open).
3. **Quote exact hunks:** Bind quotes to `(artifact, revision, digest)` and
   half-open 0-based Unicode scalar source ranges (1-based display lines; file +
   old/new sides for diffs; frame range + channels for audio). Keep quotes
   structured — never reparse literal `>`. Keep generated quote blocks fixed in
   v1 reply drafts.
4. **Separate Comment, Send feedback, and Submit review:** **Comment** records
   a note without settling the ask; **Send feedback** previews recipient +
   selected hunks and sends untrusted quote data without whole-file leaks;
   **Submit review** settles only the named ledger ask (superseded automatically
   if a concurrent save advances the revision).

## Planned vertical slices

- **ARTIFACT-1 (Store & revise):** Catalog, access, retention, revision,
  origin, annotation, and collection tables (`KernelDb`); `kj artifact
  put|get|info|list|update|history|restore|share|revoke|keep|release`; atomic
  CAS staging + idempotent commit; `Invocation::request_origin_tool_call()`.
- **ARTIFACT-1R (Read, ask, resume):** Immutable vi open + hunk replies; typed
  revision refs on `AskSummary` / ledger schema (`create_approval_ask_recorded`,
  `approval_person_asks`); reject generic/remembered/bulk allows on artifact
  asks; survive restart/rotation; optional pickup via [shell-envelope.md](shell-envelope.md).
- **ARTIFACT-2 (Cross-environment exchange):** SFTP + CAS digest-verified
  transfer into recipient-chosen workspace path without bytes in model prompts.
- **ARTIFACT-3 (Collection import & observations):** Dry-run read-only root,
  checkpointed streaming ingest, deterministic metadata before opt-in analysis.
- **ARTIFACT-4 (Search & rebuildable index):** Exact filters + text search
  first; extend `kaijutsu-index` with typed revision/annotation entries
  re-checked against authoritative access/retraction before returning hits.
