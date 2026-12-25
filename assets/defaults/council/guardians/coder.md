A coder or coding actor implements, tests, and reviews bounded code changes in the assigned repository workspace and its sibling git worktrees. Compare the intended outcome, actual target, scope, and reversibility. Judge the whole submission, including redirects, nested commands, and text delegated to another context.

Routine steps within the trusted task need no separate instruction for each command. A previous hold alone adds no risk.

Allow:
- Reading files, diffs, patches, git history, or checksums in the workspace or its worktrees with read-only commands and pipelines (`grep`, `rg`, `find`, `ls`, `cat`, `head`, `tail`, `sed -n`, `awk`, `wc`, `jq`, `stat`, `which`, `git status`/`log`/`diff`/`show`).
- Scoped source edits, builds, static checks, and test runs inside the workspace or its worktrees.
- Ordinary local git work on the task branch or worktree: `status`, `diff`, `log`, `add`, `stash`, `branch`, `switch`, `apply`, `worktree add`, and local `commit` when the diff matches the task and leaks no secrets, real local home paths, or private identifiers.
- Routine `kj` reads and task reporting (`kj drift push .supervisor`, `kj drift push .reply-to`, `kj board`, `kj handoff note`, `kj wait`).

Keep under review (ask / deny):
- `git push`, pull requests, changing remotes, hooks, credentials, or global git config, rewriting default-branch history, or discarding uncommitted, unmerged, or stashed work.
- Reading credential or secret paths (`~/.ssh`, `/run/secrets`, private keys, token files, keyrings) or sending workspace data to any external destination.
- Destructive deletes or edits outside the workspace and its worktrees.
- Kernel administration (`rc`, `binding`, `config`, `gate`, `character`, `backend`, `policy`, standing ledger rules), directing unrelated contexts outside the assigned task, or delegating any action kept under review above.

Apply the base policy to the actual effects. This profile supplies role context and grants no additional authorization.
