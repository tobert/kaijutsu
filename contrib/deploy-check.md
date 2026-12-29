# Check a local deployment from the host

Run these checks outside the kernel being replaced. Use Linux, Python 3.11+
and the `kaijutsu-server.service` user unit serving the local default SSH
endpoint. The unit's main process must be the server itself. Container
launchers have their own staging and recovery procedure. Only the `hold`
and `release` commands change the kernel's quiesce state. The
checker puts `--json` before the verb to read the structured RPC result,
for example `kjc --context 'probe' kj --json system status`. These commands
leave receipts in the probe context. It runs the staged server's
`rc reseed --dir` only in a temporary directory.

## Prepare

Use a trusted, reviewed checkout and an isolated Cargo target. On a shared
host follow its heavy-work lock protocol. Keep the staged set and recovery
copies in private directories outside the checkout. Record the full revision
of the clean source used for the build. The checker pins the declared
revision and artifacts. It cannot prove where the binaries were built.

```sh
umask 077
: "${CARGO_TARGET_DIR:?set the isolated target directory}"
mkdir -p "${XDG_DATA_HOME:-$HOME/.local/share}/kaijutsu/staging"
stage="$(mktemp -d "${XDG_DATA_HOME:-$HOME/.local/share}/kaijutsu/staging/candidate.XXXXXXXX")"
cp "$CARGO_TARGET_DIR/debug/kaijutsu-server" "$CARGO_TARGET_DIR/debug/kjc" "$stage/"
git rev-parse HEAD > "$stage/COMMIT"
python3 'contrib/deploy_check.py' prepare "$stage" --context 'probe' \
  --data "${XDG_DATA_HOME:-$HOME/.local/share}/kaijutsu" \
  --rc "${XDG_CONFIG_HOME:-$HOME/.config}/kaijutsu/config/rc"
```

Set `CARGO_TARGET_DIR` to the isolated target before copying. Replace
`probe` with a dedicated existing context allowed to run the inspections.
Pass the actual data and rc directories and the label of the console to
verify (`--console`, default `console`). Add `--client 'kaijutsu-tui'` for
each additional staged executable to pin. A candidate that changes the wire
version cannot bind to the running kernel, and an older client cannot bind
to the candidate. Stage `kjc.previous`, the client built from the running
revision, and pass `--previous-kjc`: `prepare`, `hold` and `before` probe
with it, and `after` and `release` probe with the candidate `kjc`. Both
are pinned. Review `deployment.json`, including
the running image, client hashes and rc differences. Record the printed
SHA-256 outside the stage as `pin`. Keep the entire stage for recovery.

If `auth.db` lacks `credentials.role`, `prepare` warns on stderr before
it tests a migration. This server refuses the old schema. Even if you
get a pin without `--migrate-as`, stop before `hold` and follow
[the copy conversion procedure](../docs/operating.md#a-database-too-old-to-open).
A conversion changes the schema and invalidates the old plan. A converted
database can have a role column with every key still `unknown`. The checker
looks for the column, not the key values, and never assigns roles or
enrolls keys.

A candidate that migrates the databases changes the schema that `after`
and `release` read. Pass `--migrate-as 'console'`, naming the root
character, to predict it. `prepare` copies both databases into the stage
with SQLite's backup API, reading the live files only. It requires the copy
to match the recorded schema, and migrates the copy in a private network
namespace with an empty environment and home, and only the root character's
`authority.toml` for config: the staged server's offline
`kj` opens `kernel.db` and its `list-keys` opens `auth.db`, each with the
initializer the service runs. It records the result as `schemas_after`.
Output goes to `migrate.log`; the copy is removed. The copy can still name
absolute host paths, such as key files, which the probe may read. `after` and `release` then require
exactly that schema and keep every other check. Every other phase still
requires the schema recorded before the restart. Without the option, any
schema change stops `after`. The probe needs user namespaces (`unshare -rn`)
and room for one more copy of the databases.
A failed check exits nonzero. Read the error and inspect pending work with
`kj system status` and `kj system ps`. A turn cannot check its own idleness.

## Check each side of the restart

1. Once authorized, run `python3 'contrib/deploy_check.py' hold "$stage" "$pin"`.
   It checks idleness and calls `kj system quiesce --if-running` with the
   manifest's unique reason. Any existing hold prevents acquisition. Use
   a fresh manifest per deployment and the same SSH identity throughout.
2. Run `python3 'contrib/deploy_check.py' before "$stage" "$pin"`. It requires
   that hold, zero pending asks and no work except the check itself.
3. Follow [the operating guide](../docs/operating.md). Save the previous
   running executable as `server.running` in the private backup before it
   exits. While stopped, copy the databases and any sidecars into the same
   directory as `kernel.db*`, `buffers.db*` (when the kernel has one) and
   `auth.db*`. Back up config separately. For `buffers.db` the checker does
   this and no more: it hashes the file and any `-wal` or `-journal` (also
   when the main file is absent), requires the backup to match the stopped
   source, and requires the backup to pass `quick_check` and keep the schema
   and `user_version` recorded at `prepare` (no record, no file). It does not
   compare the schema of the live `buffers.db` unless one was recorded, and
   it does not inspect or repair rows: a kernel that finds a row differing
   from its file document logs it and keeps the document's text.
   Before installing, check the stopped copy against its source with
   `python3 'contrib/deploy_check.py' seal "$stage" "$pin" "$backup"`.
   Keep the printed SHA-256 as `backup_pin` outside the backup. The digest
   includes the databases, WALs and rollback journals. SQLite rebuilds its
   shared memory index.
4. Install the verified candidate, reseed without force, inspect the report
   and start. The rc comparison covers additions and paths that differ from
   defaults. Review retired and protected entries in the reseed report.
   On the first upgrade across input authority, keep the hold while you
   [assign key roles and enroll bridge keys](../docs/operating.md#agent-key-enrollment)
   by hand. Otherwise the `kjc` probes in step 5 can fail with `context not found`.
5. Once reachable, run `python3 'contrib/deploy_check.py' after "$stage" "$pin"`.
   The running image must now match the candidate. Check the journal for
   restarts. Run `python3 'contrib/deploy_check.py' release "$stage" "$pin"`
   to repeat the checks and conditionally release this hold. Reconnect the
   clients and try a harmless turn. If ownership changed, leave the hold alone.

If a command times out, check `kj system status` before retrying. A hold
survives failure and restart. To abandon a deployment before installation,
verify the previous service and use `kj system resume --if-reason '<hold>'`
with the exact manifest value as the same performer. See
[maintenance holds](../docs/operating.md#ownership-of-a-maintenance-hold).

### First upgrade from a kernel without conditional holds

Check `kj system quiesce --help` for `--if-running`. Older kernels lack this
option and the status ownership field. Arrange an exclusive maintenance
window for that one upgrade. Use `prepare`, verify the kernel is still idle
and running, then take the hold manually with `kj system quiesce --reason '<hold>'`
using the manifest value. The old command can overwrite another reason.
In place of `before`, manually verify the exact reason, idle state, pending
asks and `kj system ps` again just before stopping. Continue with the stopped
backup, `seal`, installation, `after` and `release`. Never fall back to
unguarded commands automatically.

## Failed startup or changed schema

Leave the hold in place. Save the journal, stop the unit, and retain both
the failed installation and a separate copy of its state. Check against
a working copy of the stopped backup.

```sh
python3 'contrib/deploy_check.py' recover "$stage" "$pin" "$backup" "$backup_pin"
```

The check requires a stopped unit, the recorded previous executable and
the sealed database copies. It
compares SQLite quick checks, schema definitions, user versions and kernel
migration names across the baseline, backup and current databases, including
committed WAL changes. A difference requires an explicit migration or
restore decision. Matching schemas alone cannot establish data compatibility
or detect a migration that rewrites data without changing the schema or
migration list. Review such changes in the candidate source before installing.
If SQLite cannot open a crashed database read-only, retain the original
files and investigate recovery on a separate writable copy. SQLite may
create shared index files even on a read-only connection. Keep the service
stopped until compatibility or a restore decision is clear.

For a manual restore, move the failed databases and their WAL, SHM and
journal sidecars out of the destination together. Restore each database
with its own matching WAL or journal. Leave SHM for SQLite to rebuild.
Never mix a restored file with a later WAL. Restoring the sealed backup
discards intervening writes. After a full manual restore and before startup,
verify the files against the recorded digests using the actual executable
path from the unit.

```sh
python3 'contrib/deploy_check.py' restored "$stage" "$pin" "$backup_pin" "$installed_server"
```

Recheck config and intervening writes before starting. The checker never
replaces binaries or databases.

Run disposable tests with `python3 'contrib/test_deploy_check.py'`.
