# Operating the live kernel and container runtime

## The systemd service

The kernel host runs `~/bin/kaijutsu-server` as a systemd **user** unit.
Matching copies of `kaijutsu-mcp`, `kaijutsu-audiod`, `kjc`, `kaijutsu-tui`,
and `kaijutsu-acp` live alongside it in `~/bin` from the same staged release
set — a build in a checkout never replaces the running executable.

```bash
systemctl --user restart kaijutsu-server.service
systemctl --user status kaijutsu-server.service
```

Environment variables require a restart; `kj backend set` and config trees
hot-reload. Check `kj system status` for pending asks and active turns first.

## Deploy workflow

Use [contrib/deploy-check.md](../contrib/deploy-check.md) (Linux) or
[contrib/deploy-macos.py](../contrib/deploy-macos.py) (macOS LaunchAgent).
Build into a separate target, verify idleness, take a named hold, stop the
unit, back up `kernel.db`, `buffers.db`, `auth.db` (and their `-wal`/`-shm`
sidecars) together, run `kaijutsu-server rc reseed` (no `--force`), start the
new binary, and verify before releasing the hold.

Never restore `kernel.db` and `buffers.db` from different points in time;
disagreements record in `file_buffer_divergences` and log errors.

CLI admin subcommands (`kaijutsu-server`): `bootstrap`, `consolidate-console`,
`init`, `add-key`, `set-key-role`, `enroll-agent-key`, `revoke-agent-key`,
`remove-key`, `list-keys`, `list-characters`, `pair-qr`, `authority`, `rc`,
`skills`, `cleanup-storage`, `kj`.

To retire a legacy non-root `console_ctx` offline (after upgrading and backing
up with the server stopped):

```bash
kaijutsu-server consolidate-console --as '<person>' --replace '<full-model-console-id>'
```

### Ownership of a maintenance hold

`kj system quiesce` stops new turns; only the performer that took the hold
can release it with `kj system resume`. Use unique IDs on deploys:

```sh
kj system quiesce --if-running --reason '<unique-id>'
kj system resume --if-reason '<unique-id>'
```

`--if-running` refuses any existing hold. A direct `kjc` call uses the SSH
authenticated principal; a model shell uses its performer. If the holder is
unavailable, a person with `system` may run `kj system resume --force`.

## A database too old to open

The kernel refuses a `kernel.db` below `schema-floor-v1`, and the server an
old `auth.db`, before writing anything. Always work on a stopped copy and keep
the originals.

**With the `last-migrations` tag:**

```bash
systemctl --user stop kaijutsu-server.service
data="${XDG_DATA_HOME:-$HOME/.local/share}/kaijutsu"
work="$HOME/kaijutsu-migrate"
mkdir -p "$work/kaijutsu/kernel"
cp -p "$data"/auth.db* "$work/kaijutsu/"
cp -p "$data"/kernel/kernel.db* "$work/kaijutsu/kernel/"

git worktree add ~/src/wt/last-migrations last-migrations
(cd ~/src/wt/last-migrations && cargo build --release -p kaijutsu-server)
XDG_DATA_HOME="$work" ~/src/wt/last-migrations/target/release/kaijutsu-server migrate-keyring
sh contrib/check-schema-floor.sh "$work/kaijutsu/kernel/kernel.db" "$work/kaijutsu/auth.db"
```

On `PASS` for both, move originals aside into a fresh `$data/before-migration`
directory (`mkdir` fails if already present), then copy the migrated files in.

**By hand:** compare against `crates/kaijutsu-kernel/src/kernel_db/floor/floor.sql`
(fresh) and `floor_upgraded.sql` (migrated: keeps `input_doc_snapshots`,
`input_oplog`, and `context_bindings.binding_rc_write`), skipping `INSERT`
lines. Inspect historical row transforms via `git show last-migrations:<path>`
under `crates/kaijutsu-kernel/src/kernel_db/` (`migrate*.rs`),
`crates/approval-ledger/src/schema.rs`, and `crates/kaijutsu-server/src/`.
Insert `schema-floor-v1` into `kernel_migrations` **last**, only after every
row conversion matches, then run `contrib/check-schema-floor.sh`.

## Host key administration

`add-key`, `set-key-role`, `remove-key`, `list-keys`, and `init` edit
`auth.db` directly as the service user (no RPC; `init` also writes `kernel.db`
so run it stopped).

- **Roles:** `user` (types into the person's contexts, opens
  `kaijutsu-console`), `agent` (bridges), `kaishd` (execution providers),
  `device` (headsets and control surfaces), `audio`, `video`, `unknown`.
  [ssh-subsystems.md](ssh-subsystems.md) says which subsystems each may open.
- **`add-key '<file>' --as '<name>'`:** non-root characters default to
  `unknown`. Root characters require an explicit `--role`
  (also with `--rebind`). `--role user` requires `--fingerprint 'SHA256:...'`.
- **`set-key-role 'SHA256:...' user --as '<name>'`:** requires matching `--as`.
- **`remove-key 'SHA256:...'`:** exact fingerprint only; deletes its agent
  enrollment and warns if it was the root's last `user` key.
- **`init --as '<name>' --key '<file>'`:** binds key with role `unknown` until
  `set-key-role ... user --as`.

### Input authority

Typing into a context (edit, submit, prompt, `authorBlock`) and REPL RPCs
(`replAttach`, `replExec`, `replInterrupt`, `replReset`) require a live root
person's `user` key (re-read from `auth.db` per call). REPL statements meet
the `shell` facade check, `PreCall`, `PostCall`, and `OnError` hooks, and gate
tiers (asks resume in the context's shell, not the REPL). `shell_execute` accepts that key
or the context's own live non-console performer. `kj help` and quiet
`kj cas get|info|list|log` reads need neither.

### Agent key enrollment

Bridges (`kaijutsu-mcp`, `kaijutsu-acp`, `kjc`) acting from a person's root
console need an explicit enrollment tying one non-root key to one live root:

```bash
kaijutsu-server enroll-agent-key 'SHA256:...' --as '<agent-name>' --owner '<root-name>'
kaijutsu-server revoke-agent-key 'SHA256:...'
kaijutsu-server list-keys
```

An enrolled key may run only: `session attach`, `context create <own>`,
`character show <own>`, `session show|list` (`session` verbs reach own bindings only), and
`context archive <full-id> --confirm` (own context under that owner). Everything
else there is refused. `remove-key`, `add-key --rebind`, or `set-key-role`
ends enrollment.

On the first upgrade across input authority, `prepare` and the macOS
preview warn if `auth.db` lacks `credentials.role`. This server refuses
that schema. First [convert a stopped copy](#a-database-too-old-to-open).
The conversion gives existing keys the role `unknown` and enrolls none.

After installation, keep the hold. Before `kjc` probes the new server,
run `list-keys` with the installed `kaijutsu-server`. Run
`set-key-role '<fingerprint>' user --as '<root>'` for keys the person
types with and `enroll-agent-key` for each verified bridge key. Confirm
the rights with `list-keys`. The warning checks only the column, not
whether any key has the right role.

### Stored objects

Any character reads stored objects (`kj cas get|info|list`, `kj block cat`,
`/v/cas` shell/SFTP/RPC `Vfs` reads) unless its sheet sets `reads_cas = false`
(`kj character set '<name>' --no-cas`, person-only). Every admitted or refused
read logs a row in `cas_reads` before returning bytes (fails closed if the row
cannot be written; inspect with `kj cas log [--character '<name>'] [--hash '<h>'] [--limit N]`).
Writes (`kj cas put|rm`) require `operator`. Not recorded: stat/list of
`/v/cas`, file tool or `kj cp` reads, and kernel-internal turn/render/evidence
reads. `cas_reads` rows are never pruned.

## Block rows and offline cleanup

Conversations and `File` documents persist directly in `blocks`, `block_chunks`,
and `block_payloads` (older databases may still hold unused `oplog` and
`doc_snapshots` rows; see [storage.md](storage.md)). `block_row_divergences` records
unreadable rows or tombstone faults found on load (lengths only, never text).

With the server stopped, inspect or reclaim unreferenced legacy `File`
documents (not referenced by `contexts` or `dirty_file_buffers`) with:

- `kaijutsu-server cleanup-storage --dry-run` (strictly read-only; never bumps
  `ledger_generation`)
- `kaijutsu-server cleanup-storage --backup <path> --create-backup` (acquires
  `KernelLock`, creates and verifies a sealed backup via `VACUUM INTO`, deletes
  unreferenced `File` docs in one transaction, and runs `VACUUM`)

## `/config` and the kernel's state

`/config` trees are read-only to characters across shell, file tools, vi,
`kj cp`, RPC `Vfs`, and SFTP (grant specific paths in host-only
`rc/<character>/config-writes.toml`; see
[character-authority.md](character-authority.md#config-writes)). No mount
serves the kernel's state directories (`kernel.db`, CAS, index, `auth.db`,
host key), even to a person's key. Verbs that take host paths bypass the VFS
and enforce the same refusal. Only a person runs `kj db backup` (never into
state directories).

## macOS LaunchAgent and containers

- **macOS LaunchAgent:** `contrib/install-launchd.sh` installs
  `~/bin/kaijutsu-server` as `local.kaijutsu-server` (logs in
  `~/Library/Logs/kaijutsu-server.log`). Upgrade via
  `python3 contrib/deploy-macos.py --context '<probe>' --migrate-as '<console>' --deploy`
  (omit `--deploy` to preview). If the preview warns about missing key
  roles, `--migrate-as` fails on the copy before taking a hold. Use
  `launchctl`, not `systemctl`, to stop the service for conversion.
  The tool probes immediately after startup. If the new server is running
  but `kjc` reports `context not found`, check [key roles and enrollment](#agent-key-enrollment)
  before releasing the hold. For a failed start follow
  [database recovery precautions](../contrib/deploy-check.md#failed-startup-or-changed-schema).
- **Rootless Podman:** `contrib/kaijutsu.container` runs
  `localhost/kaijutsu:dev` (UID/GID 10001, `--read-only`, `--cap-drop=all`,
  `/var/lib/kaijutsu` state, `/workspace` mount).
- **Agent dev image:** `contrib/agent-dev/` (`localhost/kaijutsu-agent-dev`)
  builds via `contrib/agent-dev/build.sh` (refuses uncommitted edits under
  `crates/` or `assets/`). `kaijutsu-run` promotes `bin/staged/` → `bin/current/`
  with trial rollback (`KJ_TRIAL_SECONDS=60`, `KJ_TRIAL_CRASHES=3`; previous
  DB copy kept in `previous/db/`).
