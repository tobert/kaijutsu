# Operating the live kernel and container runtime

## The systemd service

The kernel host runs the kernel as a systemd **user** unit from a release build
installed at `~/bin/kaijutsu-server`. The deploy checklist installs it, so
a build in the checkout never replaces the running executable. The
`kaijutsu-mcp` that Claude Code and Codex run, `kaijutsu-audiod`, `kjc`,
`kaijutsu-tui` and `kaijutsu-acp` are copies in `~/bin` from the same staged set.

```bash
systemctl --user restart kaijutsu-server.service   # a few seconds to accepting
systemctl --user status kaijutsu-server.service
```

Environment variables need a service restart, while `kj backend set` and config trees hot-reload. Before bouncing, check `kj system status` for pending asks and in-flight turns.

## Deploy workflow

Use the [host deployment checklist](../contrib/deploy-check.md) for the
Linux user unit. Build into a separate target so a test build cannot
replace the service executable. The staged client can read structured
results directly, for example `kjc -c 'probe' kj --json system status`.
The flag goes before the verb. Use an existing context that can inspect
the kernel.

Check work and ask counts, establish a named quiesce hold, then stop the
unit. Verify the stopped database copies and their sidecars before installing
the candidate. Run `kaijutsu-server rc reseed` while stopped and review
local differences. After starting, verify the executable, console identity,
databases, work and hold from outside the kernel before resuming.

The kernel keeps the unsaved text of edited files in `buffers.db`, beside
`kernel.db`. It is the second copy of an unsaved edit while the file's
document stays the first, so back it up and restore it together with
`kernel.db` and its sidecars, and never restore one without the other. A
kernel started from an older backup records any row that disagrees with the
document it recovers in `file_buffer_divergences` and logs an error naming
the path. The deploy check pins `buffers.db` when it exists.

### Ownership of a maintenance hold

`kj system quiesce` stops new turns. The performer that took the hold can
use `kj system resume` to release it. Repeating the same hold reports that
it already exists. Another performer or a different reason cannot replace
it. `kj system status` shows who holds the kernel, why and for how long.

The system capability covers inspection and control. A direct `kjc`
command uses the principal authenticated over SSH, even when the probe
context belongs to another character. A model's shell tool acts as its
performer. Switching between those two paths can change the owner. A
rotation keeps the same character and preserves its hold. Retiring the
holder leaves the kernel quiesced until a person releases it.

Use `kj system quiesce --if-running --reason '<unique-id>'` for deployment.
It refuses every existing hold, even one with the same reason. Run
`kj system resume --if-reason '<unique-id>'` as the same performer.
The kernel compares the owner and reason when clearing the durable hold.
Use a fresh ID each time. The reason is visible to operators.

If the owner is unavailable, a person with the system capability can use
`kj system resume --force` after coordinating with the other operators and
verifying that the service can accept turns. This overrides any current hold.

## A database too old to open

The kernel refuses a `kernel.db` below its schema floor, and the server an
`auth.db` in an old shape, before writing anything. Always work on a copy,
with the service stopped, and keep the originals.

**With the last build that could migrate.** The tag `last-migrations` marks a
commit whose build still migrates and writes the floor marker,
`schema-floor-v1`.

```bash
systemctl --user stop kaijutsu-server.service
data="${XDG_DATA_HOME:-$HOME/.local/share}/kaijutsu"
work="$HOME/kaijutsu-migrate"   # a directory that does not exist yet
mkdir -p "$work/kaijutsu/kernel"
cp -p "$data"/auth.db* "$work/kaijutsu/"
cp -p "$data"/kernel/kernel.db* "$work/kaijutsu/kernel/"

git worktree add ~/src/wt/last-migrations last-migrations
(cd ~/src/wt/last-migrations && cargo build --release -p kaijutsu-server)
XDG_DATA_HOME="$work" ~/src/wt/last-migrations/target/release/kaijutsu-server migrate-keyring
sh contrib/check-schema-floor.sh "$work/kaijutsu/kernel/kernel.db" "$work/kaijutsu/auth.db"
```

Run the last line from a current checkout. `migrate-keyring` opens both files,
runs every `kernel.db` migration and converts `auth.db`. On `PASS` for both,
move the originals and their `-wal` and `-shm` files aside, then install the
copies:

```bash
keep="$data/before-migration"
# One chain: nothing is copied over a file that was not moved aside first.
# `mkdir` fails if an earlier attempt's originals are still in "$keep".
mkdir "$keep" "$keep/kernel" &&
mv "$data"/auth.db* "$keep/" &&
mv "$data"/kernel/kernel.db* "$keep/kernel/" &&
cp -p "$work"/kaijutsu/auth.db* "$data/" &&
cp -p "$work"/kaijutsu/kernel/kernel.db* "$data/kernel/"
```

**By hand, if that build no longer works.** The target for `kernel.db` is one
of two files in `crates/kaijutsu-kernel/src/kernel_db/floor/`, without their
`INSERT` rows:

- `floor.sql` is a database created at the floor.
- `floor_upgraded.sql` is a migrated one. It keeps what a migrated database may
  keep and a new one lacks: the tables `input_doc_snapshots` and `input_oplog`,
  and the column `context_bindings.binding_rc_write`.

Drop nothing from the copy. Add and rewrite only what a migration would have.
Compare the copy with both targets:

```bash
floor=crates/kaijutsu-kernel/src/kernel_db/floor
q="SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY type, name"
for target in floor floor_upgraded; do
  rm -f "/tmp/$target.db"
  grep -v '^INSERT' "$floor/$target.sql" | sqlite3 "/tmp/$target.db"
  echo "== $target"
  diff <(sqlite3 "/tmp/$target.db" "$q") <(sqlite3 "$work/kaijutsu/kernel/kernel.db" "$q")
done
```

Column order and SQL layout may differ; tables, columns, constraints, indexes
and triggers may not. Several migrations also moved or rewrote rows. That code
is gone from this checkout: read each file with `git show
last-migrations:<path>`, under `crates/kaijutsu-kernel/src/kernel_db/`:

| File | Beyond adding columns |
|---|---|
| `migrate_senpai.rs` | computes each context's supervisor; drops structural edges |
| `migrate_context_characters.rs`, `migrate_cast.rs`, `migrate_fold.rs` | move casts and context characters into slots and `contexts` |
| `migrate_rc_dir.rs`, `migrate_console.rs` | assign and rename rc directories; relabel the console |
| `migrate_slot_roles.rs` | renames the chat slot to `model`, deletes other roles, archives judge shadows |
| `migrate_type_melt.rs`, `migrate_context_shadows.rs`, `migrate_council_backends.rs` | drop context types; move shadow marks; rename backend kind `mk` to `council` |
| `migrate_shell_facade.rs` | swaps the `shell` and `shell_readonly` grants; applying it twice swaps them back |
| `migrate.rs` | rebuilds tables to drop `CHECK` constraints and to reshape `embedding_config`; grants `house` and `supervise`; rewrites old values |

The ledger's steps (column renames, the `seat_bump` fill, table rebuilds,
replaced triggers) are in `git show
last-migrations:crates/approval-ledger/src/schema.rs`. For `auth.db` read `git
show last-migrations:crates/kaijutsu-server/src/auth_db.rs` and `git show
last-migrations:crates/kaijutsu-server/src/migrate_keyring.rs`: usernames
become characters in `kernel.db` before their columns go.

Write the marker **last**, then run the check:

```sql
INSERT INTO kernel_migrations (name) VALUES ('schema-floor-v1');
```

The marker is the only record that the rows were converted. The check and the
kernel believe it, so a database marked early opens half migrated.

## Host key administration

`kaijutsu-server add-key`, `set-key-role`, `remove-key`, `list-keys` and `init` edit `auth.db` as the service's own Unix user, with no server RPC. They are the person's path for enrolling keys, and they work while the service runs. `init` also writes `kernel.db`, so run it with the service stopped. Same-uid access to `auth.db` is trusted, so the checks below make a wrong enrollment deliberate; they do not stop a local user who can edit the file.

Every bound key signs in as its character. A key's role decides what a person's key may do: `user` lets it type into the person's contexts (input authority, below) and approve console assist proposals on its own root console. `specialized-mcp` and `unknown` do neither. Binding a key to a root character (a person) and promoting it to `user` are therefore the significant acts.

Input authority. Typing into a context (edit, submit, prompt, `authorBlock`) needs a `user` key of the person at the top of the context's supervisor chain; the role is re-read from `auth.db` on every call. The kernel REPL (`replAttach`, `replExec`, `replInterrupt`, `replReset`) takes that key alone, asked again on every call against the context the REPL's shell runs in now (it follows rotation and `kj context switch`); a connection that performs the context gets the refusal any other caller gets, and an interrupt it sends stops nothing. Each REPL statement then meets the shell's `PreCall` hooks and gate tiers, under the REPL's principal and session, before it runs. `PostCall` hooks and the `shell` facade check do not apply to the REPL. Its reply has no refusal arm, so a denial or an ask fails the call with the refusal's text, a hook's substitute result fails it with a fixed message, and the statement does not run. An ask opened there resumes as a shell run in the context, not in the REPL. Other shell (`shell_execute`) takes that key or the connection's own seat: the connection is the context's performer, and the context is live, not archived, not a person's console and not an assist context or copy. Own-seat shell needs no key role. Any authenticated key of the performing agent is eligible, subject to every existing capability, gate and approval check. Limiting it to `specialized-mcp` keys is possible future hardening and is not done. `kj help` and `kj <verb> --help` need neither: they render text from the verb's parser, raise no ask and write nothing. A quiet `kj cas get|info|list|log` read needs neither: any character reads stored objects, decided by its own sheet and recorded (see "Stored objects" below). A hook mirror may author under its agent session identity (`PrincipalId::for_agent_session`) only into its own seat; the block's author is that session id, which no character sheet names, so mirrored text is distinguishable from a person's input.

- `kaijutsu-server add-key '<file>' --as '<name>'` on a non-root character binds the key with role `unknown`, as before.
- On a root character, `--role user|specialized-mcp|unknown` is required, also with `--rebind`. Without it the command refuses, changes nothing and lists the three roles.
- `--role user` also needs `--fingerprint 'SHA256:...'`, equal to the key file's fingerprint (`ssh-keygen -lf '<file>'`). A given `--fingerprint` that does not match refuses for any role.
- `kaijutsu-server set-key-role 'SHA256:...' user --as '<name>'` needs `--as` equal to the key's bound character. Setting `specialized-mcp` or `unknown` needs nothing.
- `kaijutsu-server remove-key 'SHA256:...'` deletes that one key and its agent enrollment. The fingerprint must match exactly: no pattern, comment or character name selects a key. An unknown fingerprint fails and changes nothing. It prints the key's character, role and comment, and warns when it was the last `user` key of a root character. The character is kept, and a connection already signed in with the key stays up until it ends.
- `add-key`, `set-key-role` and `list-keys` print each key's effective rights. `init` binds its key to a new or promoted root with role `unknown` and prints the same line: the key is a full key for that root and cannot approve console assist until `set-key-role ... user --as` is run. `init` stays two flags so first-run and recovery remain scriptable.

Enroll a person's dedicated console key:
`kaijutsu-server add-key /work/example/new.pub --as '<root-name>' --role user --fingerprint 'SHA256:...'`

Old invocations that now refuse:

| Old | Now |
|---|---|
| `add-key <file> --as <root>` | add `--role <role>` |
| `add-key <file> --as <root> --rebind` | add `--role <role>` |
| `add-key <file> --as <name> --role user` (any character) | add `--fingerprint 'SHA256:...'` |
| `set-key-role <fingerprint> user` | add `--as <name>` |

`kaijutsu-server init --as <name> --key <file>`, plain `add-key` to a non-root character, `set-key-role <fingerprint> unknown|specialized-mcp` and `list-keys` are unchanged. The `list-keys` table gains a RIGHTS column.

### Agent key enrollment

A key's role does not say which person an agent works for, and the kernel does not guess. An agent that binds its own session or makes its own context from a person's root console (the Claude Code and ACP bridges, `kjc`) needs an **enrollment**: the operator ties that one key to that one person. Nothing is enrolled by default, no old key is enrolled by being old or by name or role, and enrolling gives no role, no root authority and no way to speak as the person. Only the server CLI, run as the service's Unix user, writes enrollments; no RPC, `kj` verb or MCP tool does.

An enrolled key may do exactly these from its owner's root console, and every call is checked again against `auth.db`:

- `session attach`, `context create <own character>`, `character show <own character>`, each naming only the agent's own character. The seat is the agent's own: performed by its character, under the console (or the person's MCP hub), answering to the console, with no setting but `--cwd`;
- `session show` and `session list [--agent A]`, which a bridge reads to end a session. They show an enrolled key only its own bindings (sessions of contexts its character performs under that person), whatever filter is named; another agent's session reads as no binding;
- `context archive <full id> --confirm` of a seat the agent's own character performs under that person.

Everything else there is refused as before: other verbs, other characters, other parents, a shell, a draft, a prompt, an authored block. A key with no enrollment is refused all of it.

```bash
kaijutsu-server enroll-agent-key 'SHA256:...' --as '<agent-name>' --owner '<root-name>'
kaijutsu-server revoke-agent-key 'SHA256:...'
kaijutsu-server list-keys        # RIGHTS shows "enrolled to <root-name> (own seat only)" or "not enrolled"
```

`--as` must be the character the key is bound to, and not a root; `--owner` must be a live root character. A `user` key and an already enrolled key are refused, changing nothing. The record lives in `auth.db` (table `agent_enrollments`, one row per fingerprint). The table is added when the file is opened, enrolls nothing, and an older binary still reads the file: it names its columns and ignores the table. Removing a key deletes its enrollment, `add-key --rebind` ends it, and so does any change of the key's role (`set-key-role`, in either direction). The row records the character and the role the key had when enrolled, so a key an older binary moved to another character or gave another role is not enrolled either; it is enrolled again only by a new `enroll-agent-key` (a `user` key cannot be). An approved action that was held for the person runs after they answer, with the asking connection gone, so the kernel asks `auth.db` again then, naming the agent and the person and not the key: a create runs only while some key bound to that agent is enrolled to that person. One whose key was revoked, rebound or re-roled in the meantime runs as refused and makes nothing, unless a second enrolled key of the same agent and person remains.

**First start of a kernel with input authority.** A kernel from before key roles has no `set-key-role` or `enroll-agent-key`, so these steps come after the new server is installed. The upgrade leaves every key with role `unknown` and enrolls nothing. Until the steps are done, every prompt, shell and bridge bind fails with `context not found`, including the `kjc` probes of the deploy checker. Model turns the kernel drives itself are not affected.

Run them with the installed new `kaijutsu-server`, while the deployment hold is still in place. They work with the service running or stopped.

1. `kaijutsu-server list-keys`: sort the keys into the person's own (bound to the root character), agent keys a bridge uses (the MCP bridge, the ACP agent, `kjc`), and keys you cannot attribute.
2. `kaijutsu-server set-key-role '<fingerprint>' user --as '<root-name>'` for each key the person types with. One `user` key is enough for the checker: `kjc` then reaches any context under that person.
3. `kaijutsu-server enroll-agent-key '<fingerprint>' --as '<agent-name>' --owner '<root-name>'` for each agent key. A key that two people share, or that you cannot attribute, stays unenrolled; `remove-key` one that nothing uses.
4. `kaijutsu-server list-keys`: confirm each RIGHTS reads `console assist` or `enrolled to <root-name> (own seat only)` as intended and nothing else changed.
5. Finish the deployment checks, release the hold, then start a session through each bridge and check that it binds and that ending it archives its context.

**Rotation.** Bind the new key (`add-key`), enroll it, check a session through it, then `revoke-agent-key` the old one and, once nothing uses it, remove it. Revocation applies on the agent's next call; seats it already has are untouched.

**Recovery.** A key enrolled to the wrong person: `revoke-agent-key`, then `enroll-agent-key` again with the right `--owner`. An agent locked out after a rebind or restore: `list-keys` shows `not enrolled`; enroll the current fingerprint. A bridge refused with `context not found` is unenrolled, enrolled to a person whose root console it is not naming, or running a verb outside the list above.

### Stored objects

Any character reads stored objects, whichever context it names: `kj cas get`, `kj cas info` and `kj cas list` (also as quiet `executeKj` reads), `kj block cat` of a block whose content is a stored object, `kj block list --content-type` and `kj block cat --latest` with a media type (which read the type of each stored object behind the context's blocks), a shell read of a file under `/v/cas`, an SFTP open of one, and a read of one through the RPC `Vfs` capability, which is how the app fetches stored media. One switch on the reading character's sheet decides each read: `reads_cas`, on by default. A person turns it off with `kj character set '<name>' --no-cas` and on again with `--cas`; a character that is not a person cannot change it, its own included. A principal with no character sheet reads.

Every read, allowed or refused, writes one row to `cas_reads` in `kernel.db` before anything is returned: when, the reading character, the requesting principal, the context (none for SFTP, and none for a `Vfs` read on a connection that has joined no context), the object (none for `ls` and for a media-type filter), the route, and whether it was allowed. A media-type filter writes one row per command, not one per stored object it inspects. The app reads an object over `Vfs` in chunks; a read at offset 0, or of an object the capability has not admitted yet, writes a row, and the chunks that continue it do not. `kj cas info` does not show where an object lives on the host. A read whose row cannot be written fails and returns nothing. `kj cas log` lists the rows newest first; `--character '<name>'` and `--hash '<hash>'` narrow them, `--limit` caps them (default 50), and `kj --json cas log` gives the structured rows. Writes keep their rule: `kj cas put` and `kj cas rm` need the `operator` capability.

Not recorded: listing or stat of `/v/cas` (names and sizes only), including `Vfs` `snapshot` and `getattr`, a file tool read or `kj cp` of a `/v/cas` path, and the reads the kernel makes on a verb's or a turn's behalf (media blocks hydrated into a model request, `kj audio render`, `kj play`, track playback, council evidence). The rows are never pruned.

## Block rows

A conversation's blocks are also written as rows (`blocks`, `block_chunks`,
`block_payloads`) in the transaction that journals each change. The journal
stays the source of truth: a context always loads from it.

At start, each conversation's rows are read back and compared with the
replayed journal. A context with no rows yet gets them from the replay. A
difference, or a row that cannot be read, does not stop the start or refuse
the context. The kernel logs an error naming the context, the first differing
block and field (lengths only, never text), adds or counts a row in
`block_row_divergences`, and rebuilds that context's rows from the replay.
The comparison always runs; it cannot be switched off, because rows left stale
would fail the next change to a block they lack.

A recorded divergence means the rows were wrong, not the conversation. The
table holds one row per context, block and field, with `seen_count` and
`last_seen_at`; a count that keeps rising across starts is a rebuild that does
not converge, which is a bug in how the rows are written.

Run an older binary against the same `kernel.db` and it journals changes
without writing rows. The next start of the newer binary records each such
context as a divergence and rebuilds its rows.

An offline tool that opens `kernel.db` read-only, or a database no server has
migrated yet, skips this entirely.

## `/config` and the kernel's state

Every `/config` tree is read-only to a character: a model's shell, an agent
key's shell or MCP session, the file tools, vi, `kj cp`, the RPC `Vfs`
capability and SFTP all refuse a change there and still read. The person
writes through their own client with their `user` key, not a bridge key; the
rc lifecycle writes as before. `kj rc add` and `kj rc rm`, for a `house`
holder, write canonical rc script paths and nothing else, after a person
allows the call unless a written grant covers the path; `kj config reset`
meets the caller's reach. To let a character write named trees or paths,
write `<config-root>/rc/<character>/config-writes.toml` on the host
(`docs/character-authority.md`, Config writes). No context, verb or rc
script can write that file. A character makes no link inside a tree, even
under a grant.

No mount serves the kernel's own state, to anyone: the data directory
(`kernel.db`, stored objects, the index) and the directory that keeps
`auth.db` and the host key (by default `$XDG_DATA_HOME/kaijutsu`). The
read-only host root names them in a listing; every read, stat, list, write
or move at or below them is refused, whatever the spelling (`..`, `.`, `//`,
a link). This includes the person's own key: the mounts see no caller. A
`/config` tree kept inside the data directory still reads through
`/config`. Verbs that take a host path without the VFS refuse the same
directories, for every caller: `kj block cat --out`, `kj block original
--out` and `kj cas get --out` will not write there, and `kj cas put`, `kj
play`, `kj midi send sysex @<path>`, `kj audio beats` and `kj audio render
--soundfont` will not read there or read a grant file. Only a person runs
`kj db backup`, and not into these directories. Change kernel state with `kj` and
keys with the server CLI above.
A process holding `exec` runs as the service's Unix user and can still open
them.

A deploy of this rule changes what agents can do. Before it, a context with
`file:write` could change `/config/kernel` (the council policy, `gate.toml`)
and its own rc scripts. Grant what a character legitimately maintains in
`config-writes.toml` first.

## The macOS LaunchAgent

On macOS, `contrib/install-launchd.sh` builds a release binary, copies it to `~/bin/kaijutsu-server`, and runs it as the LaunchAgent `local.kaijutsu-server`, logging to `~/Library/Logs/kaijutsu-server.log`. Re-running it deploys a new build. Bootstrap the kernel first, with the agent stopped:

```bash
launchctl bootout gui/$(id -u)/local.kaijutsu-server            # stop
kaijutsu-server kj -- embedding show                            # any kj verb, offline
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.kaijutsu-server.plist
```

The agent's environment holds only `PATH`, `RUST_LOG`, and any `XDG_DATA_HOME` or `XDG_CONFIG_HOME` from the installing shell, so backend keys come from files. launchd restarts a failing server every 5 seconds without limit.

### Upgrade an existing LaunchAgent

Run [deploy-macos.py](../contrib/deploy-macos.py) from a separate Mac terminal
as the logged-in owner, with Python 3.11+, Cargo and your usual SSH identity.
Use a clean, reviewed checkout and an exclusive maintenance window. This is
for the installer above on localhost:2222 with no custom config mounts.
It preserves the plist and replaces only the server, not your clients.

```sh
python3 contrib/deploy-macos.py --context probe --migrate-as console --deploy
```

Replace `probe` with an idle, existing context for `kjc` with system access,
and `console` with the root character. Use `--console LABEL` if the console
context has another name. Omit `--deploy` to preview without taking a hold.
Each run builds locked release binaries in an isolated target and keeps a
private stage under your home directory. Probes leave command receipts.
`--migrate-as` is required to deploy. It tests both migrations on disposable
copies with networking denied by `sandbox-exec`. As with the [Linux
checker](../contrib/deploy-check.md), the copies can name host paths and
schema checks cannot detect data-only changes. Review migrations first.

Review the revision, hashes and rc changes before typing `deploy`. Keep the
printed stage path and hold reason. The tool checks idleness, takes the hold,
stops the job, backs up the stopped databases and sidecars, config, executable
and plist, and reseeds without force. It checks the new process, schema,
console and guardians before releasing its hold. Reconnect and try a turn.

#### The first upgrade across input authority

A LaunchAgent kernel from before key roles stops partway through this
upgrade. The tool installs and starts the new server, then its `kjc` check
fails with `context not found`, because no key has a role yet. It exits with
the hold in place and the new server running. Model turns and the databases
are fine. Finish by hand in the same terminal:

```sh
~/bin/kaijutsu-server list-keys
~/bin/kaijutsu-server set-key-role 'SHA256:...' user --as 'console'
~/bin/kaijutsu-server enroll-agent-key 'SHA256:...' --as '<agent-name>' --owner 'console'
```

Promote the key you type with, and enroll each bridge key, as described in
[agent key enrollment](#agent-key-enrollment). Replace `console` with the
root character. Then check the kernel and release the hold with the staged
client, using the stage path and hold reason the tool printed:

```sh
stage='<printed stage path>'
"$stage/kjc" -c 'probe' kj --json system status
"$stage/kjc" -c 'probe' kj system resume --if-reason '<printed hold>'
```

The status must show `quiesced_by_caller: true`, the printed reason, and no
turns or asks before you resume. Compare `shasum -a 256 ~/bin/kaijutsu-server`
with `kaijutsu-server` in `plan.json`. The tool replaces only the server, so
install the matching clients next: copy `kjc` from the stage, and build and
copy `kaijutsu-mcp`, `kaijutsu-tui` and `kaijutsu-acp` from the same revision
if you use them. Restart each bridge and try a turn. Later upgrades run
straight through.

On failure, inspect `launchctl print gui/$(id -u)/local.kaijutsu-server`,
the log and, if reachable, `kj system status`. A hold survives a restart.
Check `plan.json`, `backup/database.sha256` and `backup/reseed.log` in the
stage. A partial backup is not a restore point. Keep failed state separately;
follow the [database recovery precautions](../contrib/deploy-check.md#failed-startup-or-changed-schema)
before any manual restore. Do not resume until you verify the installation.

## Rootless Podman and container setup

The Kaijutsu container image (`localhost/kaijutsu:dev`) runs as the non-root `kaijutsu` user (UID/GID 10001).

Run rootless Podman on the host:

```bash
mkdir -p /tank/kaijutsu/kernel-data /tank/kaijutsu/workspace

podman run --detach --name kaijutsu \
  --userns=keep-id:uid=10001,gid=10001 --user kaijutsu \
  --init \
  --cap-drop=all --security-opt=no-new-privileges \
  --read-only --tmpfs /tmp:rw,noexec,nosuid,nodev,size=1g \
  --publish 2222:2222 \
  --mount type=bind,src=/tank/kaijutsu/kernel-data,dst=/var/lib/kaijutsu \
  --mount type=bind,src=/tank/kaijutsu/workspace,dst=/workspace \
  localhost/kaijutsu:dev
```

- **State directory:** `/var/lib/kaijutsu` holds auth, config, and kernel data.
- **Workspace:** `/workspace` is the project working mount.
- **Bootstrap:** Run `bootstrap` with `--backend` and `--api-key-file` when initializing a fresh kernel instance with read-only secret mounts.
- **Quadlet integration:** Systemd user unit configurations in `contrib/kaijutsu.container` manage container lifecycle under `~/.config/containers/systemd/`.

## Agent development image

`localhost/kaijutsu-agent-dev`, from `contrib/agent-dev/`, is the kernel on Arch with Rust, `capnproto`, and
`mold`, so contexts can build and test kaijutsu in the container. Its base is a layer from
`~/src/homelab-arch-containers` at the host's package versions, so release binaries built on the host run in it.

```bash
~/src/homelab-arch-containers/scripts/prime.sh contrib/agent-dev/packages
~/src/homelab-arch-containers/scripts/build.sh arch-base arch-dev
cargo build --release -p kaijutsu-server -p kaijutsu-mcp -p kaijutsu-acp
KJ_DEV_BASE=localhost/arch-dev:latest contrib/agent-dev/build.sh    # default base: localhost/arch-rocm
```

`build.sh` refuses a tree with uncommitted changes under `crates/` or `assets/`, so build from a clean checkout
when others are editing main. `kaijutsu-dev@.container` runs one project's kernel per instance; `bootstrap.sh
<project>` prepares its state, and `check.sh <project>` probes the paths its contexts write.

### Binary updates and rollback

The entrypoint, `kaijutsu-run`, runs the kernel from `/var/lib/kaijutsu/bin/current/`, which it seeds from the
image on first start. To update without a new image, copy the binaries into `bin/staged/` and restart the unit:

```bash
bin=~/kj-dev/<state>/kernel-data/bin
mkdir -p $bin/staged
cp target/release/{kaijutsu-server,kaijutsu-mcp,kaijutsu-acp} $bin/staged/
git rev-parse --short HEAD > $bin/staged/COMMIT
systemctl --user restart <unit>
```

At start, a staged `kaijutsu-server` is promoted: `current/` becomes `previous/` with a copy of `kernel.db` in
`previous/db/`, and `staged/` becomes `current/`. Each start logs the set's commit and each binary's sha256.
A promoted set is on trial until one run lasts 60 s (`KJ_TRIAL_SECONDS`). If it exits nonzero sooner three times
in a row (`KJ_TRIAL_CRASHES`), the wrapper moves it to `bin/failed-<time>/` and restores `previous/`, and the
unit's restart runs the restored set. Rollback does not restore the database; the copy is in `current/db/`.
A set off trial is never rolled back, and a stop by SIGTERM never counts as a crash.

To roll back by hand, stop the unit, move `current/` aside, rename `previous/` to `current/`, and start it.
