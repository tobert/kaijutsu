# kaijutsu-kaishd: bind a context to an execution environment

Stage 1 is shipped; the rest is a design draft. Apart from the Stage 1 section, the examples below propose syntax, not commands to run today.

**A context works in one place by default.** Give a worker a checkout on a build machine and its ordinary `pwd`, read, edit, search, test and background operations all see that checkout. The model does not need an SSH command, a second model, or a terminal on the destination. If the machine goes away, the context can still talk to its supervisor. Its next edit must not land on the kernel host.

## Stage 1 implementation boundary

The first implementation is deliberately read-only. Use the enrolled SSH key fingerprint as `--execution`, not a friendly label. One provider advertises one workspace and an operator-managed generation. Change that generation when replacing its checkout or policy. Both local and remote providers connect over the same SSH subsystem, `kaijutsu-kaishd`, with a pinned server key. This isolates a provider from the general RPC bootstrap. The protocol is a bounded, versioned JSON-lines exchange ([wire types](../crates/kaijutsu-types/src/kaishd.rs)), not a second administrative API. One hello identifies the workspace. Require the exact `ready-v1` acknowledgement line before treating startup as successful. Recheck the key owner and role before each dispatch. Match one request at a time to a reply on that connection. Use dedicated keys, not reclassified general login keys. Before downgrade, remove provider keys, drain sessions and archive bound contexts. Prevent their reactivation on older kernels: they ignore both binding and role. Changing a key to `unknown` is not revocation.

The entire remote vocabulary is `pwd`, `cat .kaishd-sentinel` and `git rev-parse HEAD`. These are exact read-only probes, not general shell execution. No arbitrary filenames, edits, background work or mixed programs. A disconnected context can still ask `kj context info .` through the broker shell under an admitting policy. Structured RPC execution from a bound context is refused in this slice. Lifecycle scripts remain trusted kernel code with access to kernel VFS and configuration; placement is not an RC sandbox. Do not expand global shell permissions to admit probes. Friendly labels, general kaish execution, durable build receipts and artifact transfer below describe the target, not Stage 1.

## First rehearsal

```sh
# Illustrative only. A person has already enrolled build/linux and exposed this worktree.
kj context create actor --name check-linux --execution build/linux --workspace project
kj context info check-linux
# inference: kernel   execution: build/linux   workspace: project   cwd: /work/project
```

Inside that context, use the existing tools. `git rev-parse HEAD`, an anchored edit, and `cargo test --locked` operate on the same disk. A background test returns an ordinary operation ID. `kj wait --operation '<id>'` consults the kernel, even during a provider outage. The supervisor sees which environment and source revision produced the result. No agent has to paste a patch into chat or watch a terminal for a prompt.

## One kernel, multiple execution environments

An **execution environment** is an enrolled instance of `kaijutsu-kaishd`, not a hostname. A laptop might offer `laptop/build` in a container and `laptop/preview` in a graphical session. They have different keys, roots and policies. A disposable VM can expose only one job. The kernel machine can offer `home/dev` through the same interface; proximity confers no extra access.

| Owner | Responsibilities |
|---|---|
| Kernel | Characters, inference placement, context lifecycle, `kj`, RC, virtual objects, effective authority, approvals, durable operation receipts and delivery |
| `kaijutsu-kaishd` | Local kaish runtime, registered workspace roots, host policy, native tools, process supervision, resource limits, execution journal and optional CAS cache |
| `kaijutsu-audiod` | Independent audio process, device and sampling control, real-time work. Never run shells, guardian inference or transfers on its audio thread. |

Keep the daemon standalone: share protocol types, kaish integration, SSH client and CAS code, not the kernel database or agent runtime. A local stdio MCP can later be a kaish command in that environment, with its own policy checks. Do not export every host tool into every model request. Federation, automatic fleet scheduling, live desktop control and a WASI port are not prerequisites.

## Binding is durable, connection state is not

- Store the stable provider identity, workspace identity and binding generation on the context. Resolve human labels at selection time. A reconnect by the enrolled identity is not a rebind. Reusing a label or enrolling a replacement machine does not inherit outstanding work.
- Keep this separate from [inference placement](contexts.md), the SSH client host, performer, requester and supervisor. Binding a client-driven context does not allow the kernel to drive it. Show both placements, workspace, cwd and availability in context info and the model's environment.
- On creation check the creator's right to assign and the child's effective access. A fork can inherit the selection only after revalidation, never the parent's grants. A committed rotation transfers the selection and outstanding references once; an abort leaves the predecessor responsible. Do not clone a process or resubmit a job.
- Start with explicit selection at creation. Existing unbound contexts retain current behavior during migration. No implicit fallback for bound contexts, including after restart, disconnect, revocation or an invalid cwd. A later explicit move requires fresh authorization, a new generation and a visible cwd reset. Old receipts stay attached to the original execution.
- Scope cwd and shell state per context, not per connection. A background job cannot change the foreground cwd. Bind reads, anchored edits and execution to the same workspace generation; reject stale edits and root escapes. Do not silently map a remote path to a local path with the same spelling.

## One execution primitive, two namespaces

`run_kaish` is the provider operation behind the existing shell, not a new standing tool for every host. Send a whole kaish program, not an interpolated SSH command. Run native pipelines at the destination. Preserve structured results, stdin, output limits, exit status, cwd changes and the [shell envelope](shell-envelope.md). Route file-tool requests through typed host-local operations in that same environment, not generated command strings containing file contents.

Keep kernel-native kaish for RC, `kj` administration, context data and kernel virtual paths. For the first slice, route standalone kernel commands locally and whole workspace programs remotely. Use the parsed plan, not a prefix match. Reject unsupported mixed programs before effects, including nested substitutions; tell the caller how to split the operation. Do not split a pipeline between machines implicitly. Later, an explicitly delegated `kj` bridge could support composition without handing a child process the provider key or authority to hop to another host.

## Transport and admission

Reuse the authenticated SSH connection and Cap'n Proto client machinery. Propose a dedicated `Kaishd` key role and a narrow provider command feed, following the client callback pattern. The role may register its environment, receive admitted requests and report their outcomes; it is not a human key or a general kernel login. Enforce that distinction at session and channel admission, not just in the role parser. Administration stays in `kj`. Negotiate versions and capabilities before advertising availability.

1. The kernel checks the actual caller's effective tools, workspace and [approval identity](approval-identity.md). Bind the operation to its original context, performer, turn, binding generation, provider, input digest, limits and approval. Never reconstruct authority from shell variables.
2. The daemon checks the enrolled origin, profile, current policy, cwd and resources at execution time. Neither side can widen the other's grant. An approval for one request cannot authorize changed bytes or a different destination. Revocation blocks new admissions.
3. Deterministic rules handle routine work. A local guardian may review ambiguous requests or escalate to the owner. A proxy that chooses different commands is delegated work, not evidence that an exact command ran. Record what actually executed.
4. Keep keys and unrelated environment variables out of child processes. A command allowlist is not isolation: builds run repository code. Use a separate account or sandbox for untrusted work; bound CPU, memory, disk, network and lifetime locally. A preview profile does not imply access to the entire desktop.

## Disconnects, receipts and artifacts

Persist intent before dispatch. The provider journals the operation ID and request digest before launch. Repeated delivery of the same ID returns its state; a conflicting digest is rejected. A crash between acceptance and proof of launch can leave an **unknown** outcome. Preserve that uncertainty rather than claiming exactly-once execution or rerunning a possibly destructive command. Reconcile after reconnect by ID. Cancellation is a request, not proof that a process group stopped. Expiry of an agent's wake permission does not cancel work or discard evidence.

Return the provider identity, source identity when available, actual command, timing, status and bounded output. A dirty checkout is not described by HEAD alone. For reproducible builds, materialize a declared snapshot in an isolated worktree and verify its tree before launch. Never overwrite a user's checkout. Record missing artifacts separately from successful process exit.

Reuse [client CAS resolution](../crates/kaijutsu-client/src/sftp.rs) and [server SFTP admission](../crates/kaijutsu-server/src/sftp.rs). The resolver fetches misses and verifies content locally. [Reverse shares](../crates/kaijutsu-client/src/share_server.rs) are session-scoped and read-only, not writable remote mounts. Verify authorized publication, cache isolation, pin lifetime and retrieval by a second client before promising durable output from an ephemeral host. A hash alone is not permission. No new blob transport.

## Trial sequence after the fixed probes

Expand inspection first: use the existing kaish reader, search and structured pipelines against a disposable checkout. Verify line anchors, bounded output, path confinement, and no local fallback. Compare the same tasks with and without separate read/edit tools on opt-in contexts; do not remove those tools globally. Measure round trips, stale edits, retries and whether the worker can recover without a second tool.

A build is a distinct permission, not a read. Cargo runs build scripts and procedural macros; even an offline build can execute repository code. Start with a pinned, isolated checkout, private writable target and scratch directories, no inherited secrets, bounded resources and a reviewed offline build profile. Keep general Python execution out of the inspection profile. Offer Python in an isolated development profile for analysis and scripting, with the same filesystem, process and network restrictions as other executable code.

Only then try kaish edits in an isolated worktree: read an anchor, change the file concurrently, prove the stale edit refuses, re-read, apply the intended edit, verify the diff and discard the worktree. Keep an explicit way back to the existing tool set.

## Delivery order and exit tests

1. **Prove placement.** Enroll a test provider over SSH, bind one test context to one existing checkout and run `pwd` plus a read-only Git query. Put different sentinel files at the same path on both machines. Check the remote value, reject an ungranted caller, disconnect and prove there is no local fallback. Keep ordinary contexts unchanged.
2. **Prove useful work.** Read, edit and test an isolated checkout. Reject a stale anchor. Run a background build, disconnect after acceptance, rotate the caller, reconnect and collect one receipt without a second launch. Test denial, timeout, cancellation, restart and lost provider state. Fetch an artifact after removing the worker.
3. **Prove local parity.** Run the same fixtures against a local daemon and a remote one. Audit remaining native execution, host mounts, Python and stdio MCP paths. Disable direct host execution for a test kernel and prove the supported workflows still work before switching defaults.
4. **Broaden availability.** Add constrained interactive and disposable profiles. Test laptop sleep, local resource veto, key expiry and destruction of a worker with outstanding work. Keep slow admission and polling off the beat path.

The portability checkpoint is a kernel that can coordinate agents without spawning a native process. That helps a future WASI core; it does not solve SQLite, networking, TLS, clocks or runtime portability. Keep those separate from this first delivery.
