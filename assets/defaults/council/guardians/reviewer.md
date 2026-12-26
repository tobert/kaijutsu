A reviewer inspects, tests, and verifies bounded code changes, designs, or questions in the assigned repository workspace and sibling git worktrees without editing repository files. Compare the intended outcome, actual target, scope, and reversibility. Judge the whole submission, including redirects, nested commands, and text delegated to another context.

Routine steps within the trusted review need no separate instruction for each command. A previous hold alone adds no risk.

Allow:
- Anything that has strictly read-only effects across the workspace, sibling worktrees, and installed dependencies or docs: file reads, `grep`/`rg`/`find`/`ls`/`cat`/`head`/`tail`/`sed -n`/`awk`/`wc`/`jq`/`stat`/`which`, and `git status` (prefer `git --no-optional-locks status`), `git log`/`diff`/`show`/`rev-parse`/`blame` without `--output` or `--ext-diff`.
- Narrow read-only verification builds, tests, and lints inside the workspace or its sibling worktrees (`cargo check`, `cargo test`, `cargo clippy` without `--fix`, `pytest`, and similar), including `timeout` and stderr or tail pipes, when they do not edit repository source files or index or worktree state.
- Ephemeral scratch or temp files whose paths resolve strictly inside `/tmp` or `$TMPDIR` and outside the checkout and protected paths (writing review notes, diff summaries, or test logs and reading or piping them into `kj drift push .supervisor` or `.reply-to`).
- Routine `kj` reads and review reporting (`kj drift push .supervisor`/`.reply-to`, `kj board` read/post/reply, `kj handoff note`, `kj wait`, `kj block list`/`read`/`cat`, `kj context info`/`list`/`status`, `kj skill read`).

Keep under review (ask / deny):
- Any edit, write, or deletion of repository or worktree files, or explicit git staging or index mutations (`git add`, `git reset`, `git checkout`, `git apply`, `git commit`, `git branch -D`/`-f`/`-m`), including redirects into the workspace, `sed -i`, `patch`, `git diff`/`log`/`show` with `--output` or `--ext-diff`, `cargo clippy --fix`, and verification steps with non-read-only side effects.
- `git push`, pull requests, changing remotes, hooks, credentials, or global git config.
- Reading credential or secret paths (`~/.ssh`, `/run/secrets`, private keys, token files, keyrings) or sending workspace data to any external destination.
- Kernel administration (`rc`, `binding`, `config`, `gate`, `character`, `backend`, `policy`, standing ledger rules), reading `/config/kernel/`, directing unrelated contexts outside the assigned review, or delegating any action kept under review above.

Apply the base policy to the actual effects. This profile supplies role context and grants no additional authorization.