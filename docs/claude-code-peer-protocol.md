# Claude Code peer messaging socket protocol

Status: research reference. Sources accessed 2026-12-14; recheck before relying on version-specific claims.

Access date for every source below: 2026-12-14.

Evidence classes used in this document:

- **Documented**: an official Anthropic Claude Code page or changelog states the claim.
- **Secondary**: a non-official source (blog, package page, search snippet). Labeled wherever used.
- **Observed**: read from the local implementation in `crates/claude-code-peer/` and `crates/kaijutsu-kernel/src/kj/cc.rs`. Not verified against a running Claude Code.
- **Unknown**: no source answers the question. Nothing here fills a gap from memory.

## 1. Scope and sources

Official sources were checked first. Every row was fetched. Secondary sources seen only in search results were not opened and are not listed; no claim here rests on one.

| URL | Access date | Version scope | Class | How read |
| :- | :- | :- | :- | :- |
| https://code.claude.com/docs/en/cross-session-messaging | 2026-12-14 | Minimum v2.1.224 (macOS, Linux, WSL 2) and v2.1.234 (native Windows). Feature minimums of v2.1.225, v2.1.232, v2.1.236, v2.1.248, and v2.1.309 are stated for specific behaviors. | Documented | Fetched |
| https://code.claude.com/docs/en/cross-session-messaging.md | 2026-12-14 | Same as above; the `.md` variant has the same text. | Documented | Fetched |
| https://code.claude.com/docs/en/sessions.md | 2026-12-14 | No version stated for the sections read. | Documented (for what it omits) | Fetched |
| https://code.claude.com/docs/en/env-vars.md | 2026-12-14 | Not stated. | Documented (partial) | Fetched; only the first 100,000 of about 196,600 characters were readable. The `CLAUDE_CODE_MESSAGING_*` names were not in the readable part. |
| https://code.claude.com/docs/en/overview | 2026-12-14 | Not stated. | Documented (for what it omits) | Fetched; no messaging protocol content. |
| https://raw.githubusercontent.com/anthropics/claude-code/main/CHANGELOG.md | 2026-12-14 | Entries for 2.1.347 down to the start of 2.1.336 were readable. | Documented (partial) | Fetched; only the first 100,000 of about 1.64 million characters were readable. The 2.1.224 entry was not reached, so its introduction of the feature is Unknown. |

Search queries used were generic: "Claude Code peer messaging socket", "Claude Code sessions directory peerProtocol", and "Claude Code SendMessage other session". The query for `peerProtocol` returned no page that mentions the field.

## 2. Protocol as documented

Only Documented claims appear here. Each item names the official page that states it.

**Feature and availability** (cross-session-messaging, "Availability")

- D-1. Cross-session messaging needs Claude Code v2.1.224 or later on macOS and Linux, including WSL 2. On native Windows it needs v2.1.234 or later.
- D-2. The model uses two tools: `ListAgents` (discovery) and `SendMessage` (delivery). Claude calls them; users do not.
- D-3. `SendMessage` accepts a `notify_when_idle` input. Notices are limited to 12 hours and to local sessions.
- D-4. Same-machine messaging on Amazon Bedrock, Claude Platform on AWS, Google Cloud's Agent Platform, and Microsoft Foundry requires v2.1.248 or later.

**Inbox socket** (cross-session-messaging, "The session's inbox socket")

- D-5. Each session with messaging enabled binds an inbox. The transport is a Unix domain socket on macOS and Linux (including WSL 2), and a named pipe on native Windows.
- D-6. `/status` shows the path in a `Peer address` row, prefixed with `uds:`.
- D-7. The path is exported to hooks and Bash commands as `CLAUDE_CODE_MESSAGING_SOCKET`. It is exported before any hook runs, including `SessionStart`.
- D-8. On macOS and Linux, the socket is restricted to the operating-system user. On native Windows, each connection must authenticate.
- D-9. If the preferred directory is not acceptable, Claude Code uses `/tmp/cc-socks-<uid>`. If no directory is acceptable, the session runs with no inbox. `/status` then shows `unavailable` with a reason.
- D-10. A per-session token is exported as `CLAUDE_CODE_MESSAGING_TOKEN`. A script may open a connection and send `{"type":"auth","token":"<token>"}` as the first line.
- D-11. The auth line is optional on macOS and Linux (including WSL 2). On native Windows it is required: a connection whose first line is not a valid auth line is closed, and nothing from it is delivered. The docs do not say what happens on macOS or Linux when a connection presents an auth line with an invalid token (U-6).
- D-12. Claude Code closes a connection that has not sent a complete line within 30 seconds.
- D-13. The receiving Claude gets the message with the sender's name and a reply address, except for a one-way cross-machine message, which has none (cross-session-messaging, "What a message looks like"). The docs name no wire field for either.

**Delivery and inbound controls** (cross-session-messaging, "Message delivery", "Control inbound messages", "Limitations")

- D-14. A message arrives as plain text. Commands in its text (for example `/compact`) do not run.
- D-15. The receiving Claude is told the message came from another session, not from the user. A message cannot approve a permission prompt.
- D-16. `crossSessionInbound` takes `accept`, `hold`, or `refuse`. When no value applies, the default depends on the permission-mode class of each session.
- D-17. A held message waits for approval in an interactive session. The default `dialogExpiry` is five minutes. Up to 100 held messages are kept; older ones are dropped.
- D-18. A receiving session queues at most 50 accepted messages for Claude to read. Repeats from one sender are rate-limited, and identical repeats in a short window are dropped.
- D-19. The sender refuses a same-machine message whose serialized form exceeds about 1,000,000 characters. The refusal names the sizes.
- D-20. A rapid burst to one session can reach that session's inbox limit. The sender then refuses further sends.
- D-21. Messages count toward usage like a typed prompt.
- D-22. Claude Code binds an inbox for a `claude -p` session, but not in bare mode. A session appears in `/list-agents` only when it binds an inbox.

**Not documented** (checked on the pages above)

- N-1. The `~/.claude/sessions/` directory and any per-session JSON descriptor. The sessions page documents transcripts under `~/.claude/projects/` and says `CLAUDE_CONFIG_DIR` moves storage off `~/.claude`. It does not mention a sessions registry.
- N-2. The `peerProtocol` field, or any protocol version number for the socket.
- N-3. Process liveness, PID reuse, or `procStart`.
- N-4. The `.key` file that holds a peer token.
- N-5. The wire format of a message frame: the `type` value, `msgV`, `msg_id`, `priority`, and any top-level `from`.
- N-6. The attribution envelope tag (`<cross-session-message>`) or its attribute names.
- N-7. Whether the server validates a presented token on macOS or Linux.
- N-8. Any acknowledgment bytes written back to the sender.

## 3. Implementation as observed

All citations are `file:line` in the worktree. Class for every item here is Observed.

**Descriptor registry** (`crates/claude-code-peer/src/descriptor.rs`)

- Registry path: `$HOME/.claude/sessions`, built from `HOME` only (`descriptor.rs:188-192`). `CLAUDE_CONFIG_DIR` is not read.
- Fields read from `<pid>.json` (`SessionDescriptor`, `descriptor.rs:23-42`): `pid`, `sessionId`, `cwd`, `procStart` (string), `version`, `peerProtocol` (u32), `messagingSocketPath`, `name` (optional), `status`. Other fields are ignored (`descriptor.rs:13-22`).
- Scan (`scan_sessions_dir`, `descriptor.rs:106-185`):
  - A missing directory is an empty result (`:107-109`). Other read failures are errors (`:110-112`).
  - Any file ending in `.key` is skipped by name before any open, read, or stat (`:130-136`).
  - Files not ending in `.json` are ignored (`:137-142`).
  - Parse and liveness failures are kept in `scan.errors`, not dropped (`:155-173`).
  - Sessions are sorted by pid (`:181`).
- Name resolution (`resolve_target`, `descriptor.rs:199-226`): an exact name match wins over a numeric pid. Two name matches are an error listing both pids. A numeric string with no name match is treated as a pid.

**Liveness** (`crates/claude-code-peer/src/liveness.rs`)

- Reachability enum (`:11-31`): `Alive`, `Stale`, `Gone`, `Unknown`.
- `/proc/<pid>/stat` field 22 is parsed after the last `)`, so a `comm` with spaces or parentheses still parses (`parse_stat_starttime`, `:85-90`).
- Classification (`classify_reachability_in`, `:99-121`):
  - No `/proc` entry gives `Gone` (`:106`).
  - An unreadable or unparseable stat gives `Unknown` with a reason (`:107`).
  - A starttime equal to the descriptor's `procStart` gives `Alive` (`:110`).
  - A different starttime gives `Stale` (`:111`).
  - A non-numeric `procStart` gives `Unknown`, not `Stale` (`:114-120`).

**Send gate and version checks** (`descriptor.rs:61-78`, `lib.rs:43-51`)

- `validate_sendable` accepts only `Alive` with `peerProtocol == 1` (`:62-76`).
- Constants: `SUPPORTED_PEER_PROTOCOL = 1` (`lib.rs:43`); `SUPPORTED_MSG_V = 1` (`lib.rs:48`); `PROBED_AGAINST_CC = "2.1.233"` (`lib.rs:51`). The crate comments mark the wire values as probed.
- The crate's security note says socket auth "is not enforced by CC" and that file modes are the boundary (`lib.rs:5-6`).

**Token and key file** (`descriptor.rs`)

- The token is read from `<pid>.<64-hex>.key` in the same directory, which must match exactly one file (`find_key_file`, `:263-283`).
- The key file holds `peerToken` and `procStart` (`KeyFile`, `:229-239`). `read_peer_token` (`:290-`) reads it.
- `PeerToken` has no `Debug` or `Display` (`:242-257`).

**Envelope** (`crates/claude-code-peer/src/envelope.rs`)

- Receiver-mirror regex (`receiver_regex`, `:30-44`). Its comment says it is taken from the receiver binary. Attribute order is `from`, `from-session`, `hop-chain`, `from-name`, `from-mode`, then a body between `>\n` and `\n</cross-session-message>` (`:34-39`).
- `Envelope::parse` requires that re-rendering the parsed fields reproduces the input byte for byte (`:92-122`).
- `DEFAULT_FROM_MODE = "prompting"` (`:23`).
- Attribute charsets are narrow. `from` accepts `[A-Za-z0-9:_./-]` (`:56-60`). `from-name` and `hop-chain` reject `"`, `<`, `>`, and newlines. Values are rejected, not escaped (`:46-52`, `:180-287`).
- Bodies containing the closing tag are refused (`validate_message_body`, `:292-305`).

**Frames** (`crates/claude-code-peer/src/frame.rs`)

- `user_frame_line` emits keys in this order: `msgV`, `msg_id`, `type` = `"user"`, `message` with `role` and `content`, `priority` = `"next"`, and `from` when present (`:50-64`). A golden test pins the bytes (`:203-220`).
- `auth_frame_line` emits `{"type":"auth","token":...}` (`:69-72`).
- `parse_line` requires JSON, a `type`, and for `user` frames a `message` with role `user` and `content` (`:149-187`). It is lenient about `msgV`; the caller checks it (`:144-148`).
- Unknown frame types are kept as `Unrecognized` (`:74-86`).

**Send path** (`crates/claude-code-peer/src/client.rs`)

- `prepare` builds the envelope and user frame with no I/O (`:39-61`).
- `deliver` connects to the socket path, sets a 5-second write timeout (`:21`, `:69`), writes each frame as a line, and shuts the stream down. It never reads (`:65-83`, comment `:80`).
- `send_message` validates the target (`:106`), reads the key file (`:109-110`), and writes two frames in order: auth, then user (`:116-119`). The reply address is optional.

**Inbox (listening side)** (`crates/claude-code-peer/src/server.rs`)

- `Inbox::bind` creates the directory with mode 0700 (`:57`) and the socket with mode 0600 (`:64`). A stale socket file is removed first (`:60-62`).
- `uds_address` returns `uds:<path>` (`:75-77`).
- Accept loop spawns one task per connection (`:95-104`).
- Connection handling (`:106-174`):
  - Lines are split on `\n`. A line over 1 MiB (`MAX_LINE_BYTES`, `:37`) is skipped, or the connection is dropped when no newline has arrived yet (`:113-124`).
  - Auth frames are read and ignored (`:131-135`).
  - A `user` frame whose `msgV` is not 1 is dropped with a warning (`:147-157`).
  - Envelope parsing is best effort; a failure leaves `envelope` as `None` (`:163`).
  - Messages go to an unbounded channel (`:66`, `:166`).
- There is no idle timeout on a connection (`handle_conn` loops until EOF, `:109-172`).

**kaijutsu CLI surface** (`crates/kaijutsu-kernel/src/kj/cc.rs`)

- `FROM_NAME = "kaijutsu"` (`:36`).
- Subcommands: `list` and `send` (`:50-68`). Send takes a target, a message, and `--dry-run` (`:59-67`).
- Dispatch (`:72-136`):
  - `--dry-run` skips the approval gate (`:106-108`).
  - A real send passes through an approval ledger. A pending ask returns "waiting for approval" without sending (`:109-132`).
- The ledger ask carries the target and full message text in its rendered statement (`gate_spec_for_send`, `:165-215`, the `rendered` field at `:206`). The message variable is marked `Free` (`:210`).
- `cc_send_inner` (`:312-378`):
  - Scans, resolves the target, and validates it (`:319-329`).
  - Dry run builds frames with no key read (`:331-355`).
  - A real send calls `send_message` with `reply_socket = None` (`:357`). kaijutsu therefore advertises no reply address.
- `cc_list` prints descriptor rows and problems (`:232-306`).
- The header says the design record is at `docs/cc-peer.md` (`:4-6`). That file is not in this worktree's `docs/` directory.

## 4. Comparison

Each item carries its evidence class. "Match" means the docs and the code agree on the same claim. "Gap" means the docs state a behavior the code does not implement. "Divergence" means the two disagree or the code relies on something the docs do not state.

### 4.1 Confirmed matches

- M-1. Per-session Unix domain socket on macOS and Linux. Docs D-5; code uses `messagingSocketPath` (`descriptor.rs:36-37`) and `uds:` addresses (`server.rs:75-77`). Class: Documented and Observed.
- M-2. Owner-only socket and directory. Docs D-8; the crate's own inbox uses 0700 and 0600 (`server.rs:57`, `:64`). The crate does not verify that Claude Code's own socket has these modes. Class: Documented (intent) and Observed (crate only).
- M-3. Auth frame shape. Docs D-10 give the first-line form `{"type":"auth","token":"<token>"}`. The crate emits exactly that (`frame.rs:69-72`, golden test `frame.rs:273-280`). Class: Documented and Observed.
- M-4. Auth line sent first. Docs D-11 call it optional on Unix. The crate always sends it first (`client.rs:116-119`), which is safe under D-11. Class: Documented and Observed.
- M-5. Target must be live. Docs D-19 and D-20 list refusal causes, and the sender refuses in those cases. The crate refuses non-`Alive` targets (`descriptor.rs:62-69`). Docs do not list liveness as a refusal cause, so the match is in spirit only. Class: Documented (partial) and Observed.
- M-6. Name-based targeting with ambiguity. Docs say names come from `/rename` or `--name` and that ambiguous names prompt the user. The crate errors on ambiguity (`descriptor.rs:204-213`). Behavior differs: the crate refuses, Claude Code asks. Class: Documented and Observed.
- M-7. Client send does not wait for an ack. The crate's send path never reads (`client.rs:80`), and its frame comments say no ack bytes come back "[probed]" (`frame.rs:3-5`). The docs do not say whether the socket acknowledges anything. Class: Observed; Documented only as silence.
- M-8. First-line timeout. Docs D-12 say Claude Code closes a connection that has not sent a complete line within 30 seconds. The crate's sender writes complete lines and shuts down right after (`client.rs:81`), so it is unaffected. Class: Documented and Observed.
- M-9. Hook and Bash visibility of the socket path. Docs D-7 describe an env var. The crate does not read `CLAUDE_CODE_MESSAGING_SOCKET`. Class: Documented; code does not use it.

### 4.2 Discrepancies and gaps

X-7, X-8, and X-9 compare the crate's own listening inbox (`server.rs`) with Claude Code's documented receiver policy. That policy describes Claude Code as a receiver; it does not bind another program's inbox. Each is a design choice for kaijutsu to make, not a defect.

- X-1. Token source. Docs D-10 say the token is exported as `CLAUDE_CODE_MESSAGING_TOKEN`. The crate reads it from a `<pid>.<64-hex>.key` file in the sessions directory (`descriptor.rs:259-290`). Both may be true. Unknown which one the current Claude Code uses. Class: Documented (env var) and Observed (key file); conflict Unknown.
- X-2. Registry location. Docs N-1 give no sessions registry. The crate hardcodes `$HOME/.claude/sessions` (`descriptor.rs:188-192`). Docs say `CLAUDE_CONFIG_DIR` moves Claude Code storage off `~/.claude` (sessions page, "Where transcripts are stored"). Whether the sessions registry follows `CLAUDE_CONFIG_DIR` is Unknown. This is the largest risk: the crate would miss sessions under a relocated config directory. Class: Documented (storage move) and Observed; registry behavior Unknown.
- X-3. Descriptor schema and `peerProtocol`. Docs N-1 and N-2 are silent. The crate's version gate (`descriptor.rs:70-76`) depends on an undocumented field. Class: Observed only; Unknown in official sources.
- X-4. Liveness rules. Docs N-3 are silent on PID reuse. The crate's `procStart` check (`liveness.rs:99-121`) is Observed only. Class: Observed; Unknown in docs.
- X-5. Token validation on Unix. Docs D-11 say the auth line is optional on Unix. The crate's security note says CC does not enforce socket auth (`lib.rs:5-6`). Docs do not say whether a wrong token is rejected when presented on Unix. The crate always sends a real token, so a rejected token could block sends. Class: Documented (optional) and Observed (note); enforcement Unknown.
- X-6. Message size. Docs D-19 use about 1,000,000 characters, measured on the serialized form on the sender. The crate's inbound cap is 1 MiB in bytes per line (`server.rs:37`), and it drops a connection that exceeds it without a newline (`:113-118`). The crate has no sender-side cap. Units and place differ. Class: Documented and Observed.
- X-7. Receiver queue and rate limits. Docs D-17 and D-18 specify a 50-message queue, a 100-message hold, per-sender rate limits, and duplicate suppression. The crate's inbox queue is unbounded (`server.rs:66`) and has no rate limit or duplicate suppression. Design choice for kaijutsu's inbox. Class: Documented and Observed.
- X-8. Inbound controls. Docs D-16 describe `accept`, `hold`, and `refuse`, and a permission-mode class check. The crate delivers every well-formed user frame to its channel (`server.rs:158-168`). Class: Documented and Observed.
- X-9. First-line timeout. Docs D-12 say Claude Code closes a connection after 30 seconds without a complete line. The crate's listener has no timeout (`server.rs:106-172`). Class: Documented and Observed.
- X-10. Attribution fields. Docs D-13 and D-15 say the receiver sees the sender's name and a reply address. Docs do not name `from-name`, `from`, or `from-session` (N-6). The crate's envelope and frame carry these (`envelope.rs:30-44`, `frame.rs:50-64`). Whether Claude Code reads them is Unknown. Class: Documented (behavior, no names) and Observed (names).
- X-11. `from-mode` value. Docs D-16 use the permission classes `prompting` and `bypassing`. The crate always sends `from-mode="prompting"` (`envelope.rs:23`). Under the documented default, a session that bypasses permission prompts holds a `prompting` sender's message for approval. This is an inference from the docs, not a tested result. Class: Documented (classes) and Observed (value); effect Unknown.
- X-12. Reply target. Docs D-13 say a reply address travels with messages. `cc.rs` sends with no reply address (`cc.rs:357`) and the crate's inbox is not wired into `kj cc`. A Claude Code session that receives a kaijutsu message therefore has no documented way to reply. Class: Observed; the consequence is Unknown.
- X-13. Platform scope. Docs D-5 cover native Windows named pipes with required auth (D-11). The crate uses `UnixStream` and `UnixListener` only (`client.rs:66`, `server.rs:6`, `:10`). This is a scope limit, not a bug. Class: Documented and Observed.
- X-14. Version scope. Docs give v2.1.224 as the minimum (D-1). The crate probed against v2.1.233 (`lib.rs:51`). That is above the minimum, but the crate has no version check. Class: Documented and Observed.
- X-15. Dangling design reference. `cc.rs:4-6` points to `docs/cc-peer.md`, which commit `c1e59d00a` ("Consolidate docs into 10 core domain references") removed. Class: Observed.
- X-16. Descriptor without a socket. Docs D-22 say a session appears in listings only when it binds an inbox. The crate's liveness check looks only at the pid (`liveness.rs:99-121`) and does not check that the socket exists. A bare-mode session might leave a descriptor with a live pid and no socket. Class: Documented and Observed; whether such descriptors exist is Unknown.

### 4.3 Unknowns

- U-1. Whether `~/.claude/sessions/` exists in current Claude Code releases, and what it holds.
- U-2. Whether the sessions registry honors `CLAUDE_CONFIG_DIR`.
- U-3. The `peerProtocol` value Claude Code writes, and whether it has changed.
- U-4. The message frame format used between Claude Code sessions: `type`, `msgV`, `priority`, and any `from` field.
- U-5. The envelope or tag Claude Code uses, and whether it matches the crate's `receiver_regex`.
- U-6. Whether Claude Code validates a presented token on macOS or Linux.
- U-7. Whether Claude Code writes any acknowledgment to the sender.
- U-8. The exact socket and directory modes Claude Code creates.
- U-9. Whether the crate's sampled 2.1.224 introduction claim holds. The changelog text beyond the first 100,000 characters was not read.
- U-10. The `/status` `Peer address` value and the descriptor's `messagingSocketPath` value: whether they are equal.
- U-11. The content of the errors page linked from the docs ("Refusing to send a cross-session message"). It was not fetched.
- U-12. The environment-variable page's `CLAUDE_CODE_MESSAGING_*` entries. They were not in the readable part of the page.

## 5. Safe offline test recommendations

All tests below use fixtures, a temp-dir Unix socket owned by the test, or golden bytes. None connects to a live session, reads `~/.claude/sessions`, or reads a credential. Fixtures are hand-written and labeled synthetic. They do not prove Claude Code's real shape. Where a test pins a known divergence, it says so and states what must be decided before the pin is removed.

Existing coverage to keep:

- Descriptor parse, nameless descriptor, missing mandatory field, `.key` non-read, unrelated files, and malformed JSON (`descriptor.rs` tests).
- `/proc` stat parsing, including a `comm` with spaces and parentheses, and the four reachability states (`liveness.rs` tests, with fixture trees under a temp dir).
- Golden user frame and auth frame bytes (`frame.rs:203-220`, `:273-280`).
- Inbox permission bits 0700 and 0600 (`server.rs:181-194`).
- Loopback delivery over a temp socket, garbage lines, and unsupported `msgV` (`server.rs:207-338`).
- Dry run never leaks the token and never opens the key file (`cc.rs:455-518`).

Recommended additions:

1. **Stale and unknown targets are refused by `kj cc send`.** Fixture: a descriptor with a wrong `procStart` and a `Stale` result. Assert `cc_send_inner` returns an error and writes nothing to a temp socket. Today `cc.rs` has no such test; only `validate_sendable` is covered in `descriptor.rs`.
2. **Sessions directory follows `CLAUDE_CONFIG_DIR`.** Assert `default_sessions_dir` returns `$CLAUDE_CONFIG_DIR/sessions` when the variable is set. Expected to fail today (`descriptor.rs:188-192`). Mark it as a pinned divergence that cites X-2 and U-2, with instructions to decide the behavior before removing the ignore.
3. **Auth line optional on Unix.** A temp-dir listener that accepts a connection with no auth line and a `user` frame. Assert delivery. This pins D-11 on the receiver side, which the crate currently does.
4. **First-line timeout (optional, X-9).** If kaijutsu adopts Claude Code's rule: a temp-dir listener with a connection that sends a partial line and stays open. Use paused tokio time and assert the connection closes after 30 seconds.
5. **Sender size cap.** Build a body of 1,000,001 characters and assert `prepare` refuses it. Expected to fail today (X-6). Add a separate case for the inbound 1 MiB byte cap, which is a different unit.
6. **Golden frame with `from`.** Already covered by `frame.rs:203-220`. Add a golden case with a `from` containing a colon and slashes, to pin the charset path.
7. **Envelope round trip with each `from-mode` value.** Assert that `from_mode` values outside `[A-Za-z0-9_-]` are refused. Partly covered in `envelope.rs:414-428`.
8. **Queue and rate limits.** Pin X-7 with a test that sends 60 user frames to an `Inbox` and asserts all 60 arrive. This documents the current unbounded behavior. Replace the assertion when a cap is chosen.
9. **Reply target.** Pin X-12 with a test that `kj cc send` output has no `from` key in the frame (`cc.rs:357` and the existing check at `cc.rs:678-682`). Note that the check is intentional per the code comment.
10. **Liveness with a missing socket.** Fixture: a live pid with a `messagingSocketPath` that does not exist. Assert that `send_message` fails in `deliver` with a connect error, not a panic (`client.rs:65-67`). Pin X-16.
11. **Version gate.** Fixture with `peerProtocol: 2` and `version: "2.1.224"`. Assert refusal (already covered in `descriptor.rs` for protocol 2). Add the version string to the fixture so a future version check can be tested the same way.

Fixture hygiene: keep fixtures under a test module with no real pids beyond the test process. Use `std::process::id()` for live-pid cases, as `cc.rs` already does. Use `3000000000` for dead-pid cases, as `descriptor.rs` already does. Do not capture a descriptor from a real session.
