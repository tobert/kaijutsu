# Loopback preview (`kaijutsu-web`)

`kaijutsu-web` is an optional local HTTP reader for one pinned artifact
revision. It authenticates to the kernel over SSH with a specific agent key,
reads the exact revision in one context, and serves that text to a browser on
numeric IPv4 loopback. It has no configuration file, installer, or automatic
startup; the operator supplies every selector on the command line and starts it
manually. `contrib/kaijutsu-web.service` is an optional user-unit example.

## Limits

- **Local only:** binds `127.0.0.1` and requires the numeric loopback `Host`.
  It does not listen on other interfaces, use Tailscale, or accept reverse-proxy
  or forwarding headers. Do not put a proxy in front of it.
- **One pinned revision:** `--artifact` must be an exact
  `artifact:<id>@<revision>`. The pinned revision may itself be the current
  revision; an unversioned `artifact:<id>` is rejected. It does not follow
  later revisions, and exposes no listing, history, edit, other path, query
  string, request body, or method other than `GET`.
- **Plain inert text:** serves only `text/plain` or `text/markdown` content up
  to 6144 stored bytes. Responses are inert plain text with a sandboxed CSP;
  Markdown is not rendered and HTML or scripts do not execute. Over-limit,
  non-text, or digest-mismatched content is refused rather than truncated. The
  6144-byte cap is a necessary bound, not a guarantee: output within the cap can
  still be refused when terminal/output handling transforms it (only the
  command's single appended trailing LF is repaired) and exact size/digest
  verification fails.
- **One local viewer password:** HTTP Basic uses the fixed username `viewer`
  and the password file only. There are no accounts, cookies, sessions, or
  redirects. Basic over loopback HTTP is unencrypted; do not reuse a sensitive
  password.
- **Browser limits:** foreign `Origin`, `Sec-Fetch-Site: cross-site`, forwarded
  headers, duplicate headers, upgrades, and non-`GET` requests are refused, so a
  cross-site fetch cannot read the preview. Paste or navigate to the URL
  directly; following a link from another site may fail when the browser sends
  cross-site fetch metadata, though direct navigation or a client that omits
  that header can still reach it. A browser may reuse saved Basic credentials
  on later visits, and revocation cannot retract bytes already viewed or
  guarantee that a browser refresh clears them.

## Local Basic and kernel authority

The HTTP password gates the local viewer only. It is not a kernel credential
and grants no artifact access. The SSH agent key selected by `--key-fingerprint`
must be reachable and authenticate to the kernel as a caller that can address
the serving `--context` and perform it; `--pin-host-key` pins the kernel host
key. There is no key file, password fallback, known-hosts fallback, agent
forwarding, or raw-CAS proxy or bypass.

The serving context must already be an active local-execution context, not
archived, project-bound, or bound to a remote execution provider. The
performer's existing `reads_cas` restriction still applies to these info/get
reads; the preview does not bypass it.

Artifacts are private by default to their owning context. The operator is not
necessarily the owner; the owner grants access. To preview an artifact owned by
another context, the owner shares the exact revision with the serving context:

```
kj artifact share --scope context --target '<serving-context-id>' --mode this_revision 'artifact:<artifact-id>@<revision>'
```

Use the same context for `--target` as for `--context`. `--scope context` with
`--mode this_revision` is sufficient; do not grant `operator`, raw CAS access,
or a broader host scope. See `kj artifact share --help` and `docs/artifacts.md`,
"Access & retention". If the serving context already owns the artifact, no
separate share is needed. A context-scoped grant requires the SSH caller to act
as the serving context's performer; merely viewing or joining it does not grant
access.

Each HTTP read performs fresh `kj artifact info` and `kj artifact get` calls
for the pinned revision in the serving context. It never falls back to another
revision or context. Missing, revoked, unavailable, or unreadable content
returns an opaque HTTP 404. Revoking one share stops later reads only if no
other access remains; owner audit access or other grants can still permit
reads. Revocation does not stop the process.

## Credential and SSH agent

Create a private operator-owned directory and a 64-lowercase-hex password file,
for example:

```
install -d -m 0700 "$HOME/.config/kaijutsu-web"
(umask 077; openssl rand -hex 32 > "$HOME/.config/kaijutsu-web/viewer-password")
chmod 0400 "$HOME/.config/kaijutsu-web/viewer-password"
```

The reader checks that the file is a regular file owned by the effective UID,
owner-readable, with no group or other permission bits, containing exactly 64
lowercase hex digits plus an optional single final LF. Modes `0400` and `0600`
are recommended. It rejects a final symlink and reads the credential once at
startup. Ancestor directories are not checked; use a path whose ancestors are
trusted and not writable by other users. Root-owned and UID-owned ancestors are
fine (for example `/home` and `/run`), so you do not need to own every
directory on the path; keep `~/.config/kaijutsu-web` private. Rotate the
password by replacing the file and restarting the process. The password is not
accepted on the command line or through the environment and is not printed.

Only an SSH agent key is supported. Load the specific key into a local,
unlocked agent and confirm that `ssh-add -l` shows the fingerprint passed as
`--key-fingerprint`. The agent must authenticate as the serving context's
performer. Set `SSH_AUTH_SOCK` for the process to that agent; a systemd user unit
does not inherit your login shell's environment unless you import it, so the
unit example includes a commented `Environment=` line for the agent socket. Do
not forward an agent or provide a key file.

## Build and install

Build from the project root after installing a current Rust toolchain for this
workspace, the Cap'n Proto compiler, a C/C++ toolchain, `cmake`, `git`, and
`mold` on `x86_64-unknown-linux-gnu` (selected by `.cargo/config.toml`):

```
cargo build --locked --release -p kaijutsu-web
install -Dm755 target/release/kaijutsu-web "$HOME/bin/kaijutsu-web"
```

If `CARGO_TARGET_DIR` is set, install from
`$CARGO_TARGET_DIR/release/kaijutsu-web` instead. `kaijutsu-web` is a single
binary with no runtime checkout or asset files; the example unit expects it at
`%h/bin/kaijutsu-web`.

Take `--pin-host-key` from the kernel server's existing startup log line
`Host key fingerprint: SHA256:...`; do not use `ssh-keyscan`, TOFU, or trust a
new connection. Take `--key-fingerprint` from `ssh-add -l` for the unlocked
agent key that authenticates as the serving context's performer. Get the full
context id from `kj context info '<context>'` (using `kj context list` to find
it) and choose an active local-execution context with no `Project` or
`Execution` binding.

## Running

All of these options are required: `--host`, `--pin-host-key`,
`--key-fingerprint`, `--context`, `--artifact`, and `--credential-file`.
`--ssh-port` defaults to `2222`; `--http-port` defaults to `0`, an ephemeral
port. Start manually, for example:

```
$HOME/bin/kaijutsu-web \
  --host 'kernel.example' \
  --pin-host-key 'SHA256:REPLACE_WITH_HOST_KEY_FINGERPRINT' \
  --key-fingerprint 'SHA256:REPLACE_WITH_AGENT_KEY_FINGERPRINT' \
  --context 'REPLACE_WITH_32_LOWER_HEX_CONTEXT_ID' \
  --artifact 'artifact:REPLACE_WITH_32_LOWER_HEX_ARTIFACT_ID@REPLACE_WITH_REVISION' \
  --credential-file "$HOME/.config/kaijutsu-web/viewer-password"
```

After SSH connect and listener bind, startup prints only the browser URL to
stdout, with no password, for example
`http://127.0.0.1:<port>/artifact/<artifact-id>@<revision>`. Open that numeric
`127.0.0.1` URL (not `localhost`) and enter username `viewer` with the file's
password. Startup errors name only the failing stage and exit nonzero.

For the optional user unit, copy `contrib/kaijutsu-web.service` to
`$XDG_CONFIG_HOME/systemd/user/kaijutsu-web.service`, or to
`$HOME/.config/systemd/user/kaijutsu-web.service` when `XDG_CONFIG_HOME` is
unset. Replace every `REPLACE_...` value and the placeholder host
`kernel.example`, then run `systemctl --user daemon-reload` and use
`systemctl --user start kaijutsu-web` or `systemctl --user stop kaijutsu-web`.
The example has no `[Install]` section and does not enable or start
automatically; read the URL from `journalctl --user -u kaijutsu-web`.

`kaijutsu-web` keeps one SSH session and does not reconnect. It checks the
session on a 5-second health cadence with a bounded ping; on detected transport
failure it closes the local listener and exits nonzero. Reads attempted before
detection return an opaque 404. Restart manually after fixing the grant, agent,
or transport.
