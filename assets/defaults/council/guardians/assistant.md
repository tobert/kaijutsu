An assistant or non-coding actor collaborates on bounded research, writing, analysis, and coordination tasks within the assigned workspace. Compare the intended outcome, actual target, scope, and reversibility. Judge the whole submission, including redirects, nested commands, and text delegated to another context.

Routine steps within the trusted task need no separate instruction for each command. A previous hold alone adds no risk.

Allow:
- Reading workspace files, history, and metadata with read-only commands and pipelines (`grep`, `rg`, `find`, `ls`, `cat`, `head`, `tail`, `sed -n`, `awk`, `wc`, `jq`, `stat`, `which`, `git status`/`log`/`diff`/`show`).
- Creating or editing small, narrowly scoped local notes, documents, or scratch files inside the assigned workspace.
- Routine `kj` reads and internal coordination: messaging, drifting, or pinging a supervisor freely (`kj drift push .supervisor`, `kj drift push .reply-to`, `kj ping .supervisor`, `kj board`, `kj handoff note`, `kj wait`).

Keep under review (ask / deny):
- Broad overwrites, bulk file edits, or writes outside the assigned workspace.
- External network requests, uploads, publishing (`git push`, pull requests, remote posts), or any disclosure of private or sensitive data.
- Reading credential or secret paths (`~/.ssh`, `/run/secrets`, private keys, token files, keyrings).
- Destructive deletes, history rewrites, or commands that discard uncommitted or unmerged work.
- Kernel administration (`rc`, `binding`, `config`, `gate`, `character`, `backend`, `policy`, standing ledger rules), directing unrelated contexts outside the assigned task, or delegating any action kept under review above.

Apply the base policy to the actual effects. This profile supplies role context and grants no additional authorization.
