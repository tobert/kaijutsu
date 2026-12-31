---
name: reconcile-reports
description: Use Kaish records and jq to find missing, repeated and conflicting reports without mistaking a count for coverage.
---

# Which results still need attention?

Five reports arrived for three expected operations. Is the batch finished? Start from the expected IDs. Starting from the replies makes a missing result invisible.

This is a small, synthetic example, not a `kj` response schema. The IDs are strings. Keep them that way, even if they look numeric. Run both statements together in Kaish. See `help collections` for record access and `help jq` for the JSON interface.

```sh
example_run={expected: ['0042' '0043' '0044'], reports: [
  {id: '0042', outcome: pass} {id: '0042', outcome: pass}
  {id: '0043', outcome: pass} {id: '0043', outcome: fail}
  {id: '0045', outcome: pass}
]}
jq -n -c --argjson run "$example_run" '$run | [
  .expected[] as $id |
  [.reports[] | select(.id == $id) | .outcome] | unique |
  {id: $id, evidence: .}
]'
```

```json
[{"id":"0042","evidence":["pass"]},{"id":"0043","evidence":["fail","pass"]},{"id":"0044","evidence":[]}]
```

- `0042` has one distinct claim, not two independent confirmations.
- `0043` needs its authoritative receipt. `unique` sorts; the last item is not the latest report.
- `0044` has no report. Find its owner and receipt before retrying anything.
- `0045` cannot cover `0044`. It's outside the requested set and absent from the result.

The shell passes the record as data through `--argjson`. The single-quoted filter runs in `jq`, so `$id` belongs to the filter. If you already have a complete JSON document on stdin, start the filter at `[` and omit `-n`, `--argjson` and `$run |`.

For real work, check that the source succeeded and the data is complete before extracting fields. Start from `kj --json drift assignments` for expected assignments and reply records, and `kj --json context status --supervisor .` for live placement, turn state, pending asks, and latest operation receipts. A truncated preview, a missing outcome, or an inaccessible source means unknown, not a pass or an empty queue. Match the assignment, revision and attempt as well as the operation. Keep the original receipts; this summary only tells you where to look.

## Which claim did the check prove?

| Claim | Evidence to ask for |
|---|---|
| Reviewed | Exact source, reviewer family, findings and how each was resolved or left open. A source review is not a test run. |
| Tested | Tree, selected tests, pass, fail and ignored counts. Recheck the combination when two changes meet. |
| Merged | The intended branch contains the verified change and preserves concurrent edits. A detached commit is not a landing. |
| Deployable | The reviewed and tested revision can ship on its own. Any upgrade steps are known. |
| Deployed | An independent operator verified the backup, running revision and effective configuration, then ran a smoke test through the affected caller. A build is not a rollout. |

If a configuration file differs from today's default, compare it to the previous shipped versions before calling it a local edit. Use `kj skill read 'config-update'` for rc, skill, `gate.toml`, and `authority.toml` diffing. Preserve deliberate differences. Check what the upgrade actually replaces and what rollback restores, including missing files and links. A new default on disk does not prove that an existing context uses it.

If a reviewer reports a problem after a green run, check the test selection first. A test that was filtered out didn't pass. Then check how far the relevant test got: a setup failure and a failed assertion about the result call for different repairs. Record which earlier claim the new evidence replaces and which other claims still stand.
