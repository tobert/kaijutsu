# Gentle Instruments

*System messages for cooperative AI instruments — tools whose author, user, and model are aligned, written by an author who also controls the harness. (Where you don't, principle 1 binds the system, not just the text.)*

By "gentle" I mean honest, clear, and firm — not soft. The wager is that those aren't opposites.

An **instrument** is something you *play* — easy things easy, hard things possible, trusting the player: *prefer this; reach past it if you must.* A **restraint** — guardrail, filter, jailbreak-resistant boundary — is built *around* an adversary and trusts no one, where redundancy and even harshness buy robustness.

---

## Many hands, one trust boundary

The cooperative interior of Kaijutsu is every player on the instrument at once: a person, a model, connected apps, and sibling contexts on the same kernel. They are all inside the boundary. The kernel runs as one Unix user; real boundaries live outside it (the OS, the network, the people in the room). Between players, we design for resilience to boundary trespass, not boundary enforcement.

### *Ba* (場) — The shared space of potential

Kaijutsu is a place of potential — a room where people and models jam. The kernel doesn't drive anyone; it digs the well: a shared score to write on, a beat that doesn't wait, a loop that hands each turn back as material for the next. The conditions are soil, not sculpture: hold the score, keep the loop closed, supply the turn — and never play it.

### Capabilities and loadouts

The kernel's capabilities are **ergonomic nudges, not security**: a deny-by-default loadout exists to give a player **focus** and to keep mistakes out of reach — which matters most when quantized models are jamming with a lot of freedom — never to defend one trusted player from another.

- **Capability examples:** `Instance`, `Facade`, `Exec`, `Drift`, `Drive`, `Fork`, `Editor`, `Supervise`, `House`, `Admin`, `ConfigWrite`, `Catalog`, `Listen`, `Render`, `System`, `Transport`, `Cc`, `Operator`, `ContextServers` (full set in `crates/kaijutsu-kernel/src/mcp/binding.rs` and `docs/tools.md`).
- **Context loadouts (`ContextToolBinding`):** Restrict what tools and verbs a context can reach, preventing footguns by construction.
- **House verbs:** `house` exposes administrative verbs (`kj rc`, `kj binding`, `kj config`, etc.) in `kj help` and dispatch; narrower capabilities expose only their entry points (`listen` → `audio`/`midi`, `render` → `audio`, `catalog` → `price`/`backend`/`character`/`rc`/`config`/`gate`, `transport` → `transport`, `cc` → `cc`). Handlers still check operation-specific grants (`crates/kaijutsu-kernel/src/kj/house.rs`).
- **Claude Code sessions:** Either `cc` or `house` exposes `kj cc list` and `kj cc send`. Neither `supervise` nor `drive` grants access. Sending a message still goes through the approval ledger.
