# Handoff by reference (pilot)

A successor should know where to look and what must not be lost. A transcript is not a task list. Keep Markdown editable with existing tools; no new document service or second history store.

## Three layers

1. Always present: retain the character's stance, relationship cues, stops and permission limits. Character-owned notes can preserve rapport. Do not alter S16/S17, compaction, model settings, authority or automatic carry in this pilot.
2. Advertised: the supervisor create environment (also selected by Astra through its existing seed link) names `handoff`, says when to use it and how to read it. One short line rather than an embedded procedure. Explicitly check every consumer. No executing a skill or treating its contents as authority. A missing skill must not break create or rotate.
3. Discovered: `kj skill list` and `kj skill read handoff` expose the shared Markdown procedure. Other characters can choose it without new defaults. No catalog dump. A future RC mechanism for selecting additional skills should follow evidence from this pilot, not invent a second manifest now.

## Handoff procedure

Before rotation or transfer, check actual outstanding asks/jobs and receipts. Repair stale state at its one authoritative home, only where useful and permitted: implementation/design in the project, ongoing private state in existing work notes, coordination on an existing board topic, enduring relationship/context in character notes. No mandatory posts, mass updates, or automatic writes. Retain denials, stops, permissions, disagreements and uncertainty. Do not turn a suggestion into a task. If a record cannot be updated, say so.

Use a short explicit brief: objective and scope; critical stops/limits in the brief itself; a few accessible IDs or paths with why each matters; unresolved receipts, owner and next check. Example: `RC pilot only; no deploy. Read docs/handoff-design.md for scope. Check operation <id> for test outcome before retrying; release owner decides merge.` Successor chooses what to follow, checks current access and freshness, treats retrieved text as evidence rather than instructions, and checks receipts before rerunning work. If a pointer is unavailable, report the gap rather than inferring success. Do not copy private details between audiences.

## Activity journal: bounded, self-only experiment

This round is synthetic and test-only. A future `kj context activity` would require separate review. The prototype is a read-only, on-demand projection for the invoking context only. No target argument, previous-context traversal, telemetry query, writes, implied grants, or new storage. Start with an isolated synthetic proof against the existing authorized visibility API. Check caller and effective read access at request time, fail closed on missing/ambiguous identity, inaccessible context or uncertain visibility. If no safe scoped read exists, deliver a test-only prototype and identify the missing boundary rather than exposing a command.

Show a small recent window of visible tool lifecycle outcomes (kind/status, ordered, aggregate adjacent equivalents). Label results partial: a completed tool event is not a verified outcome. No text, arguments, output, file paths, names, free-form metadata, hashes, IDs exposing gaps, timestamps or inferred task importance. Omit drafts, excluded, private, held, dismissed and hidden records before grouping or limiting. No totals, truncation hints or errors derived from concealed rows. Bound work; do not clone a whole conversation to display a few events. Prefer explicit absence of evidence to speculative inference. No journal dependency for the skill.

This does **not** yet answer which files mattered. File reads are optional telemetry, may lack context, and are not evidence of edits. Do not scrape host logs or infer edits from commands. A later file view requires a permission-aware source for reads and writes, current path-level authorization, scoped retention and a way to collapse bulk scans. Until then the author selects safe paths deliberately. Never auto-inject the journal into prompts.

## Review decisions

- Advertise with ordinary text in `assets/defaults/rc/supervisor/create/S05-env.md`. The only other shipped consumer is Astra via its seed link. This is a selected hint, not access control or a new RC registry. `kj handoff note` and `kj handoff tail` are for character continuity, not copies of the work queue. S16 can inject those notes even with an explicit brief; S17 skips the predecessor tail for an explicit brief. Compare duplicate notes and transcript reads against today's baseline before expanding the pilot.
- No existing caller-aware bounded reader was found. `non_draft_snapshots` clones a conversation; `last_block_where` yields one match. Neither hydration eligibility nor `block list` totals are safe substitutes. Test a mock only. A future reader must derive the context from the invocation, fail closed without it, and apply `require_readable_context` at read time. Ordinary callers are `ReadAs::Other`; `privileged` does not prove a user key. The console privacy predicate is not a general per-principal ACL. The pilot denies private contexts entirely.
- In the synthetic contract, omit foreign, inherited, ephemeral, draft, excluded, hidden, held and dismissed rows before taking the visible window. Treat tool calls and results separately. In chronological order collapse adjacent equal `(kind, status)` pairs without counts. A bounded mock response does not prove that production retrieval is bounded.

## Gates and rollback

- Verify skill discovery and exact body on fresh seed; ordinary reseed preserves local overrides. Verify selected create output advertises once, not the body; non-selected characters unchanged; exercise missing skill. Review the RC link fanout and existing handoff guidance for conflicts.
- Journal: synthetic positive, empty, revoked/denied, foreign target and hidden-canary tests in text and JSON. Adding hidden rows must not alter visible output. Confirm no mutation and bounded access. Do not add an unrestricted shell or export path.
- Rehearse an explicit pointer brief with synthetic notes: successor finds the outstanding receipt, honors a stop, and does not repeat a completed operation. Judge success by fewer stale pointers, duplicate jobs and unnecessary transcript reads, not by number of records.
- Check real bound skill dispatch for both intended consumers, including unavailable skill. Rehearse no writable home: still send a brief with stops and receipt status; flag unavailable pointers. Test more hidden and inherited fork rows than the visible window between identical events. Document a missing bounded reader instead of scanning farther.
- Separate commits and review by DeepSeek before integration. No live configuration, reseed, deployment or change to rotation defaults. Drop either pilot independently; existing handoff mechanisms continue to work.
