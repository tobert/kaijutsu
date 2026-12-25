# A reader with one tool

`reader` answers from material already in its context. Its native `create`
scripts store one instruction and allow and load only `builtin.turn:done`.
The loader runs during creation; the reader needs no shell to read the
instruction. Neither example ships a character or changes authority files.

For a shipped example, see [supervisor's create directory](../../../assets/defaults/rc/supervisor/create/).
`06-coordination.kai` links to a shared Markdown loader. It reads the
`06-coordination.md` beside the link, after `S05-env` and before `S10-binding`.
Astra shares the environment and binding but does not select that guide.
Changing the guide changes instructions on the next create, not permissions.

When upgrading an existing supervisor, inspect `kaijutsu-server rc reseed --diff`
first. A normal reseed adds the guide but leaves an older stance in place.
Review `S00-stance.md` separately so the coordination instructions appear
once. Respect local edits and `.keep` files. Both the new and rollback
kernels must accept numeric entries while `06-coordination.kai` is installed.

## Try it in isolation

From the repository root, run the server test with a temporary kernel and
client. It installs the base and then the overlay in the **same** rc directory.
No running server, provider request or reseed is needed.

```sh
cargo test --offline --locked -j2 -p kaijutsu-server --test it rc_reader_example_wire
```

To inspect the file change alone, use a host shell from the repository root:

```sh
scratch=$(mktemp -d) || exit 1
cp -R contrib/rc-examples/reader/create "$scratch/base"
cp -R "$scratch/base" "$scratch/custom"
cp contrib/rc-examples/reader-local/create/08-local.* "$scratch/custom/"
diff -ruN "$scratch/base" "$scratch/custom"
```

`diff` exits 1 for the two additions below. The original stance and binding
stay byte-for-byte identical. The paths here are relative to `reader/create/`.

```diff
--- /dev/null
+++ 08-local.kai
@@ -0,0 +1,2 @@
+set -e
+kj block create --role system --kind text --content-type text/markdown < "$(dirname "$0")/$(basename "$0" .kai).md"
--- /dev/null
+++ 08-local.md
@@ -0,0 +1,4 @@
+# Local reporting convention
+
+Put the answer first. Label the supporting passage `Evidence:` and any
+unresolved question `Open:`. Omit empty sections.
```

## Inspect both creates

For a manual rehearsal use a disposable kernel with its own state and config,
a fresh `reader` name and an authorized operator console. Run kaish from the
repository root inside that kernel. Stop if a command fails. These commands
write to the connected kernel; do not use a live console.

In a connected console, shipped `gate.toml` holds `kj rc add` and `kj rc rm`
on an ask even for a root caller; nothing is written until the reviewer
approves each ask with `kj ledger allow '<id>'`. Pass `--content` explicitly
rather than relying on redirected stdin across approval resume (command
substitution trims a trailing newline; the automated test passes the exact file
bytes):

```sh
kj rc add '/config/rc/reader/create/00-stance.md' --content "$(cat 'contrib/rc-examples/reader/create/00-stance.md')"
kj rc add '/config/rc/reader/create/00-stance.kai' --content "$(cat 'contrib/rc-examples/reader/create/00-stance.kai')"
kj rc add '/config/rc/reader/create/10-binding.kai' --content "$(cat 'contrib/rc-examples/reader/create/10-binding.kai')"
kj character create 'reader' --rc 'reader'
kj rc plan 'reader' create
kj context create 'reader' --name 'reader-base'
```

Now add the local pair, not a second character. Install the data before the
loader: each loader reads the `.md` beside its own entry path (`$0`).

```sh
kj rc add '/config/rc/reader/create/08-local.md' --content "$(cat 'contrib/rc-examples/reader-local/create/08-local.md')"
kj rc add '/config/rc/reader/create/08-local.kai' --content "$(cat 'contrib/rc-examples/reader-local/create/08-local.kai')"
kj rc list --dir 'reader'
kj rc plan 'reader' create
kj context create 'reader' --name 'reader-custom'
```

The plan changes from `00-stance → 10-binding` to
`00-stance → 08-local → 10-binding`. Markdown is data, not a fourth step.
Check stored instructions and effective grants with:

```sh
kj context prompt 'reader-base'
kj context prompt 'reader-custom'
kj binding show 'reader-custom'
kj tool list -c 'reader-custom' --loaded
```

Only `reader-custom` should have **Local reporting convention** after
**Read the supplied material**. The plan describes discovery, not proof of
execution or effective grants. To undo the overlay for future creates, remove
`08-local.kai` and then `08-local.md` with `kj rc rm` using their full
installed paths:

```sh
kj rc rm '/config/rc/reader/create/08-local.kai'
kj rc rm '/config/rc/reader/create/08-local.md'
```

For a self-contained offline rehearsal without a running server or a writable
`$HOME`, see `rehearsal_succeeds_without_a_writable_home` in
`crates/kaijutsu-server/tests/rc_reader_example_wire.rs`
(`cargo test --offline --locked -j2 -p kaijutsu-server --test it rehearsal_succeeds_without_a_writable_home`).
It generates a temporary Ed25519 public key in the test, clears the child
environment to explicit `PATH`, read-only `HOME` and temporary `XDG_*`
directories, initializes a stopped kernel with `kaijutsu-server init`, and
runs `kaijutsu-server kj -- ...` (`rc add --content`, `character create`,
`context create`, `context prompt`, `tool list --loaded` and `rc rm`). Offline
`kaijutsu-server kj` dispatches directly against the stopped kernel under
`kernel.lock` as host administration, distinct from connected console
submission and its `gate.toml` approval asks.
