# Artifacts: exchange a file, accumulate knowledge about it

Design and work queue, not shipped. First use cases: hand a patch between execution environments without putting its bytes in a prompt, and import a sound library once, then describe it many times.

## Keep the original, keep the observations

CAS identifies bytes. An artifact identifies a named use of those bytes. Two libraries may contain the same WAV under different names, paths and licenses. Store the bytes once and preserve both records. A description is not a property of every copy of a hash.

Today `kaijutsu-cas/src/metadata.rs` stores MIME type and size in an optional sidecar. `FileStore::inspect` supplies the local **store** path, not the source path. `kj cas put` and `get --out` use kernel-host paths, not the remote workspace. Do not overload `local_path`, put a growing annotation list in the sidecar, or promise transparent remote writes before they exist.

Proposed kernel records:

- **Artifact:** stable ID, immutable CAS hash, byte size, observed media type, kind, display name, creator and creation time. Version changes to the name, description and tags. New bytes get a new ID and a `derived-from` or `supersedes` edge.
- **Origin:** source host label at capture, enrolled execution identity, workspace and generation, relative source path and original filename, import batch, actor, context, operation and time when known. Distinguish provider observations from supplied labels. Keep absolute paths private and optional. A recorded path describes history, not a fetch location or an instruction to overwrite a file.
- **Annotation:** independently addressed and authored observation, bound to the artifact and exact input hash. Include kind, optional selector (for sound, a half-open sample-frame range and channels), text or typed namespaced data, time, and supporting references. Correct or retract with a linked record. Human edits do not silently rewrite an analysis.
- **Collection:** named membership with ordering and relative library paths. A batch receipt records import work; the collection survives further imports and curation.

Keep common fields queryable. Version optional domain data such as `audio.sample_rate_hz`, `audio.channels` and `audio.frames`. Use existing kernel transactions, references and change feeds. Verify GC/pin and erasure behavior before promising retention or deletion.

## Multiple summaries, not a single summary field

For one recording, the artifact metadata view could show all of these at once:

| Source | Input | Observation |
|---|---|---|
| Local `lfm3-omni` | Original audio | “Short metallic hit with a long tail.” |
| Frontier model | Audition excerpt | “Bell-like attack, then a noisy descending resonance.” |
| Musician | Frames 0–23999 | “Keep this attack for the transition.” |

These are illustrative, not model results. Store each analysis separately with provider, model and resolved revision if known, task and prompt-template version, preprocessing or excerpt recipe, actual input hash, output schema, operation ID and time. State whether the model heard audio, read a transcript or summarized another annotation. Preserve the lineage of resampled previews. A curator may pin a preferred description without hiding disagreement. Filters should let a reader choose human, local, frontier or all observations.

Index names, paths, tags, descriptions and annotations independently. A search hit should point to the artifact **and** the matching annotation or region. Propagate corrections, visibility changes and retractions into search and embeddings. Treat imported labels and generated text as data, never instructions. Reuse shadows and the existing semantic index where appropriate; start with exact filters and text search.

## Sound-library rehearsal

1. Dry-run a registered read-only root. Report file count, bytes, supported formats, duplicates, unsupported entries and proposed collection paths. Avoid symlink escapes and unbounded traversal. No model calls.
2. Stream originals into CAS with bounded concurrency. Preserve the original encoding and sample rate; produce previews separately. Validate media, detect sources changed during the read and record per-item failures without losing good items.
3. Checkpoint a manifest by import source, collection and relative path. On retry, reconcile receipts and current bytes: skip unchanged entries, keep distinct aliases for equal bytes, create a linked revision for changed bytes. Do not silently delete missing entries. Recover a crash between storing bytes and publishing a record without duplicate membership.
4. Extract deterministic audio properties first. Queue optional analysis separately. Deduplicate a retry by authorized input, selector, recipe, model, prompt version and run identity; an intentional new run remains a new observation. Never share private annotations across owners just because hashes match.
5. Run local summaries only when requested. Send selected material to a commercial model only with explicit permission to export that audio and a separate budget. Show estimated scope, failures, cost and unknowns. No automatic spend, no implicit permission from the model name, and no indexing or inference on the real-time audio thread.

Acceptance fixture: two identical files with different paths, a different file with the same basename, a malformed file and a changed file. Interrupt and resume the import. Verify hashes, alias paths, revision history, error counts and zero inference calls. Attach two fixture model reports and a human correction; find each by source and region, then retract one and verify it disappears from ordinary search without losing the others.

## Exchange and access

Proposed `kj artifact put/get/info/list`, then `annotate`, `related`, `import --dry-run` and `search`. Attach references to drift, board posts and operation results. The recipient sees a short authorized manifest, not base64. Resolve bytes through existing SFTP/CAS caching, verify the hash and write only to a recipient-selected destination. Refuse traversal, link escapes and overwrites by default. Do not restore executable bits or launch imported material automatically.

Current CAS reads are broad and publication requires operator. Before private imports, prove the same policy covers underlying bytes, metadata, SFTP, cached copies, excerpts and search. A private metadata row cannot protect a broadly readable blob. Start with explicitly shareable fixtures only. Design narrowly scoped publication for a bound workspace rather than granting operator to workers. A drift reference is not a bearer credential.

## Work order

1. **ARTIFACT-1:** inventory current CAS writes, read policy, pins and search. Build named references and origins with local put/get/info/list, exact filters and round-trip tests. Preserve existing CAS commands.
2. **ARTIFACT-2:** exchange references via drift/boards and execution providers. Rehearse patch → remote test → report with no file bytes in model context. Add an `artifacts` skill only for verified operations.
3. **ARTIFACT-3:** resumable collection imports, typed audio facts and authored annotations. Prove multiple summaries and corrections with deterministic fixtures before any provider trial.
4. **ARTIFACT-4:** opt-in analysis, region-aware search and curation; later native app, audio and XR views. Keep private-library and commercial-export gates explicit.
