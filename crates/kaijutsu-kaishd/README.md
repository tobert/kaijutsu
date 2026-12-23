# kaijutsu-kaishd

Expose one read-only checkout on Linux with `openat2`. Enroll a dedicated provider key first. Verify the server host key fingerprint out of band. Keep the private key outside the checkout.

```sh
kaijutsu-kaishd --host kernel.example --port 2222 \
  --server-fingerprint 'SHA256:REPLACE_WITH_SERVER_FINGERPRINT' \
  --key-file /work/keys/provider --root /work/project \
  --workspace project --generation g1
```

The provider uses the key fingerprint as its identity and opens the `kaijutsu-kaishd` SSH subsystem. Workspace and generation labels each contain 1–128 ASCII letters, digits, underscores or hyphens. The provider exits with an error unless the server answers its hello with `ready-v1` and a newline within ten seconds. It serves one connection. Restart it after disconnect. Requests must match both the workspace and generation. Only these exact strings are accepted:

- `pwd` reports the canonical root selected at startup.
- `cat .kaishd-sentinel` reads up to 8192 bytes of UTF-8. Larger files fail.
- `git rev-parse HEAD` reads a detached ID or a simple branch ref in `.git` (loose or packed, with a 1 MiB packed file limit). It does not check object existence, follow linked worktrees, or interpret Git config. Pass `--deny-git` to refuse this request locally.

No subprocess runs. Reads reject symlinks, mount crossings, multiply linked files and nonregular files. Use a trusted root and a dedicated account. A request taking over three seconds ends the session. JSON lines including the newline must fit in 65536 bytes. Partial frames and writes have a ten-second deadline.

## Optional local telemetry

Set `KAIJUTSU_OTEL_FILE_DIR` to a trusted, private directory outside the checkout to append OpenTelemetry JSON lines to `logs.jsonl`. Leave it unset or set `OTEL_SDK_DISABLED=true` to disable collection. The daemon never configures network export, even when OTLP endpoints are set. It collects no dependency logs or environment resource attributes.

`kaishd.registration` records the hello exchange as successful only after the exact acknowledgement. `kaishd.request` records `admission` (`admitted` or `refused`) and includes `request.id` only for a 32-digit hexadecimal ID. Both record `outcome` (`success` or `failed`) and `duration_us`. No commands, paths, keys, output or error text enter the records. Collection is best effort: a full queue or failed sink drops records without stopping service. Shutdown allows one second to drain the queue.
