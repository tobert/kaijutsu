# Opposed Mirrors: Pinned Cross-Linked Peer Kernels

Example configuration for wiring two containerized Kaijutsu kernels
(`alpha.example.ts.net` and `beta.example.ts.net`) together with pinned SSH
host keys, distinct peer identities, and bounded causal budgets.

See `docs/opposed-mirrors.md` for the design contract and loop-safety
invariants.

## 1. Mint per-peer SSH keys and collect host key fingerprints

On each host, generate an unencrypted Ed25519 key dedicated to the peer link
(never reuse a personal `~/.ssh/id_ed25519` key) and enroll it on the opposite
kernel under a non-root `peer-actor` character:

```bash
ssh-keygen -t ed25519 -N '' -C 'alpha-to-beta' -f /work/keys/alpha-to-beta-ed25519
ssh-keygen -t ed25519 -N '' -C 'beta-to-alpha' -f /work/keys/beta-to-alpha-ed25519
```

Read each server's `SHA256:<base64>` host key fingerprint from its startup log
or host key file:

```bash
ssh-keygen -E sha256 -lf /work/alpha/host_key.pub
ssh-keygen -E sha256 -lf /work/beta/host_key.pub
```

Replace the `SHA256:REPLACE_WITH_...` placeholders in `alpha-mcp.toml` and
`beta-mcp.toml` with those fingerprints.

## 2. Install `mcp.toml` on each kernel

- Copy `alpha-mcp.toml` into kernel `alpha`'s `/config/kernel/mcp.toml`.
- Copy `beta-mcp.toml` into kernel `beta`'s `/config/kernel/mcp.toml`.

Each side launches `kaijutsu-mcp --peer '<label>'`, which binds a deterministic
`<origin-kernel>:<label>` session as agent `kaijutsu-peer`, serves model-facing
text envelopes, advertises `kaijutsu-mcp-peer-<label>` in `initialize`, and
forwards passive W3C trace baggage (`_meta["io.kaijutsu.v1.trace"]`) without
accepting remote budget inflation.

## 3. Optional: attach a pinned `kaijutsu-acp sidecar`

Drive a `beta` context from `alpha` with pinned host-key verification. Pass
`--no-mcp` when connecting with a non-root peer key: declaring callback
`mcpServers` in `session/new` requires an `OwnerUserKey` (`kaijutsu-console`)
on the target kernel (`beta`). When running a sidecar against a host where
callback `kaijutsu-mcp` is declared, `kaijutsu-acp` stamps `_meta.server = "kaijutsu"`
and `_meta.kernel_id` so callback shells dedup automatically.

```bash
kaijutsu-acp sidecar \
  --connect \
  --host alpha.example.ts.net --port 2222 \
  --pin-host-key 'SHA256:REPLACE_WITH_ALPHA_HOST_KEY_FINGERPRINT_BASE64' \
  --key-file '/work/keys/alpha-sidecar-ed25519' \
  --character 'peer-actor' \
  --backend custom \
  --label 'mirror-beta' \
  --cwd '/work/project' \
  --no-mcp \
  -- kaijutsu-acp \
    --connect \
    --host beta.example.ts.net --port 2222 \
    --pin-host-key 'SHA256:REPLACE_WITH_BETA_HOST_KEY_FINGERPRINT_BASE64' \
    --key-file '/work/keys/alpha-to-beta-ed25519' \
    --character 'peer-actor'
```
