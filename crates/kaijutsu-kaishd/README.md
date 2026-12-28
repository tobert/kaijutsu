# kaijutsu-kaishd

Execution environment provider daemon for Kaijutsu. Exposes one confined checkout on Linux with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV)` over the dedicated `kaijutsu-kaishd` SSH subsystem speaking standalone `kaishd.capnp`.

Enroll a dedicated `Kaishd` provider key first. Verify the server host key fingerprint out of band. Keep the private key outside the checkout.

```sh
# Kaibo-style read-only inspection (default: no system commands, no writes):
kaijutsu-kaishd --host kernel.example --port 2222 \
  --server-fingerprint 'SHA256:REPLACE_WITH_SERVER_FINGERPRINT' \
  --key-file /work/keys/provider --root /work/project \
  --workspace project --generation g1 --label 'inspect/linux'

# Writable + build profile (requires delegated cgroup v2 confinement unless
# --allow-unconfined-exec is explicitly passed):
kaijutsu-kaishd --host kernel.example --port 2222 \
  --server-fingerprint 'SHA256:REPLACE_WITH_SERVER_FINGERPRINT' \
  --key-file /work/keys/provider --root /work/project \
  --workspace project --generation g1 --label 'build/linux' \
  --profile exec --exec-memory-max 34359738368 --exec-pids-max 512
```

## Protocol and lifecycle

- Connects strictly over the `kaijutsu-kaishd` SSH subsystem using standalone `kaishd.capnp` (never `kaijutsu-rpc` or `kaijutsu.capnp`).
- Mints a random 16-byte `boot_id` at startup and increments `conn_seq` on each reconnect. Reconnects automatically on transport drops while exiting cleanly (status 0) when its key is revoked or registration is explicitly refused.
- Runs bidirectional 5 s / 15 s `ping` keepalives and executes admitted operations on detached 16 MiB worker threads bounded by `--max-concurrent-ops` (returning `Rejected(Busy)` immediately when full), with a bounded in-memory recently-finished cache for bounce recovery (`queryStatus` / `awaitOp`).
- Workspace and generation labels each match `[A-Za-z0-9_-]{1,128}`. Optional `--label` matches `[A-Za-z0-9_/-]{1,128}` (resolved at context creation time to the provider's stable SSH key fingerprint).

## Profiles and confinement

- `--profile read-only` (default): kaibo-style read-only inspection (`ExternalExec::Deny`, `with_allow_in_place_exec(false)`). Runs in-process kaish builtins (`pwd`, `cat`, `grep`, `find`, `glob`, `jq`, `cd`, etc.) and embedded read-only `kaish-tools-git` (`git info`, `git status`, `git log`, `git show`, `git diff`; pass `--deny-git` to disable Git completely). All writes and system commands fail closed.
- `--profile exec`: enables confined external commands with `kaijutsu-confinement` `ChildLaunchPolicy`, scrubbed child environment (no inherited host secrets), in-place `exec` refusal, and typed anchored file read/edit/write RPCs (`fileRead`, `fileEdit`, `fileWrite`) plus chunked `readArtifact` staging. Requires delegated cgroup v2 confinement by default (`--allow-unconfined-exec` opts out explicitly on non-delegated hosts). Deploy with `contrib/kaijutsu-kaishd@.service` under a dedicated `kaijutsu-work` Unix account and set `--kernel-data-dir` so startup verifies `kernel.db`, `auth.db`, `host_key`, and `rc/*/authority.toml` are unreadable.

## Optional local telemetry

Set `KAIJUTSU_OTEL_FILE_DIR` to a trusted, private directory outside the checkout to append OpenTelemetry JSON lines to `logs.jsonl`. Leave it unset or set `OTEL_SDK_DISABLED=true` to disable collection. The daemon never configures network export, even when OTLP endpoints are set.

`kaishd.registration` records the registration handshake. `kaishd.request` records `admission` (`admitted` or `refused`) and `request.id` (32-hex or UUIDv7). Both record `outcome` (`success` or `failed`) and `duration_us`. No commands, paths, keys, output or error text enter the records.
