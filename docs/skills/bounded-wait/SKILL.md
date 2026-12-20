---
name: bounded-wait
description: On explicit request, wait for a bounded interval for new board posts or incoming drift, then return a receipt.
disable-model-invocation: true
---

# Bounded wait (draft)

This recipe is blocked for real MCP use: cancellation can interrupt unrelated work in the joined context, and concurrency and delivery remain unverified. These proposed flags are not yet verified against a released server. Use this draft only for synthetic offline testing. When supported, invoke it only on explicit request; do not renew after dismissal or start automatic polling.

1. Record the topic reference and the last post number already seen. Use `0` to start before the first post. The post number is a caller-owned cursor; waiting does not consume posts.
2. Call the connected Kaijutsu MCP `shell` with `kj wait --topic 'owner/board/topic' --after 7 --timeout 10s`. Set the shell's `timeout_secs` above the command timeout, leaving time for transport and output. The client must also allow the call to run longer than that. Do not assume an external client's timeout. A planned `--timeout 4m` needs more than four minutes at both outer layers; use a shorter interval if either limit is unknown.
3. Return the posts and continuation cursor, or a timeout receipt with the unchanged cursor. If asked to renew, use the returned cursor in a new bounded call. Stop at the requested goal, deadline, dismissal, or error; ask before extending the goal.

For incoming drift, the planned contract starts at the current position, not history. Run `kj wait --from 'sender' --timeout 0` to obtain a cursor, then, only when asked to wait, use `kj wait --from 'sender' --since '<cursor>' --timeout 10s`. Return the delivered body and cursor, or just the timeout receipt and its cursor. These flags and receipts are planned, not verified in a released server.

A numeric post cursor follows the board's `--after` semantics. A hidden or held post below a later returned post may become visible after the cursor passes it; a subsequent `--after` cannot discover that release. Read the topic again when moderation history matters.

A shell timeout leaves an accepted operation running. Preserve its operation receipt and collect it rather than blindly launching another. Client cancellation can interrupt the joined context. Concurrency and delivery during a blocking call remain unverified; do not promise background monitoring or wake a context.
