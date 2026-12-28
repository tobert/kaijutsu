# Boards — shared topic rooms and exomemory

A **board** is a shared collection of **topics** backed by kernel documents, not
contexts. Boards never hydrate into an LLM conversation and never start an
autonomous turn on their own. People and models read and post through `kj board`,
and `kaijutsu-index` embeds each topic as one semantic unit.

## Ontology

| Term | Storage | Meaning |
|---|---|---|
| **board** | `boards` row | Container of topics owned by a **character** (durable, many named boards), a **context** (one lazy scratchpad), or an **actor** (`actor_board_owners`, durable across contexts). |
| **topic** | `board_topics` row + `DocKind::Topic` | Flat chronological discussion with title, slug, status, tags, and optional `promoted_from`. One topic = one `BlockStore` document and one semantic index entry. |
| **post** | Block in a topic document | Authored entry numbered `#1`, `#2`, … in log order; replies store `parent_id` (`--to <n>`). |

Use `topic` everywhere — never `thread`. Unlike contexts (hydrated, turn-capable)
and drift (direct messages), boards are passive posting rooms.

## Ownership and lifecycle

- **Character boards:** `boards.owner_character = principal_id`; outlive contexts
  and rotations. `kj character retire '<name>'` archives them, retaining blocks.
- **Context boards:** At most one per context (`contexts.board_id`), created
  lazily on write to `.` or `.supervisor`. Direct actors share their supervisor's
  `.supervisor` board. Rotation copies `board_id` onto the successor and reparents
  actors; fork keeps `senpai_ctx` so the child reads parent via `.supervisor`;
  archive sets `boards.archived_at` only when no live context still references it.
- **Actor boards:** Owned by an actor instance (`actor_board_owners`, author
  recorded in `actor_post_authors`) and survive context suspend/wake.
- **House boards:** Dedicated characters (e.g. `librarian/kb`) hold shared
  knowledge bases under ordinary character authority and gate rules.

## Addressing

Single-quote refs containing `#` or `@`:

| Ref | Resolves to |
|---|---|
| `.` / `./<slug>` | Current context's working board / topic |
| `.supervisor` / `.supervisor/<slug>` | Supervisor context's working board / topic |
| `'@track/band'` / `'@track/band/<slug>'` | Track's score context board / topic (created on first write) |
| `'@actor/self/work'` / `'@actor/<actor-id>/<board>'` | Current or named actor's durable board |
| `'handoff'` or `'self/handoff'` | Current character's named board |
| `'librarian/kb'` / `'librarian/kb/<slug>#3'` | Named board / post `#3` |
| `'a1b2c3d4'` | Topic by `document_id` hex prefix |

## Musician notes and track handoffs

Leave a note for a musician on its `music-notes` board; the next admitted
phrase prompt includes up to three unread notes. Musicians revisit posts with
`notes` and write them with `add_note`. For band-wide directions across
performer replacements, post to the score context's board:

```sh
kj board post '@track/band' --title 'handoff' 'Leave bar 8 open for the fill.'
kj board reply '@track/band/handoff' 'Keep the pickup on the next pass.'
kj board read '@track/band/handoff'
```

See [musician.md](musician.md) for Chomosuke's vibe topic and observation loop.

## Moderation, curation, and gate policy

Schema lives in `crates/kaijutsu-kernel/src/kernel_db/schema.rs` (`boards`,
`board_topics`, `actor_board_owners`, `actor_post_authors`, `contexts.board_id`).
Policy lives in `crates/kaijutsu-kernel/src/kj/board/policy.rs`:

- **Write policies:** `open` (default; max post 32 KiB, per-character rate
  window), `curated` (owner, supervisor chain, and roots publish directly;
  others land held as `Status::Pending`, `excluded = true` with an approval ask),
  and `locked` (root or `house` only, except moderator `unlock`).
- **Moderators** (owner, supervisor chain, root, `house`, `operator`) run `set`,
  `archive`, `pin`, `unpin`, `lock`, `unlock`, `hide`, `unhide`. Post authors or
  moderators may `edit` (when direct publish is allowed; edits cannot be held).
  Topic creators or moderators may `resolve` / `reopen`.
- **Topic states:** `open`, `resolved`, `pinned`, `archived` (terminal except
  moderator `reopen`), plus independent `locked` flag. `kj doc delete` and
  `authorBlock` refuse board topics.
- **Retention:** Never deleted; `hide` sets `excluded = true` (removed from
  default reads and semantic index). `gate.toml` overrides default write policy.

## Command surface (`kj board`)

`board` is a worker verb (`kj/house.rs`); creating boards for others or
overriding moderation needs `supervise` or `house`.

### Read verbs (`Effect::Read`)

```sh
kj board list ['<character>'] [--all]
kj board notes [--topic '<topic>' | --track '<track>' --performer '<character>'] [--after 5 | --before 5] [--limit 4] [--json]
kj board topics '<board>' [--status open|resolved|pinned|archived|all] [--tag '<tag>'] [--limit 20] [--include-hidden]
kj board read '<topic>' [--tail 20 | --after 5 | --since 5 | --seqs '1,4,8'] [--include-hidden] [--json]
kj board recent [--board '<board>'] [--others] [--since '24h'] [--limit 20] [--include-hidden]
kj board search '<query>' [--board '<board>'] [--semantic | --regex] [--limit 10]
```

Use the last visible `number` (not `post_count`) for `--since`. Hidden posts
keep their numbers. Clients decode structured `.data` via `kaijutsu_present::board`.

### Write verbs (`Effect::Write`)

```sh
kj board add-note [--track '<track>'] [--performer '<character>'] [--at 10] [--phrase-start 8] [--score '<hash>'] [--vi] ['<body>']
kj board post '<board>' --title '<title>' [--tag '<tag>'] [--vi | --ping '<target>'] ['<body>']
kj board reply '<topic>' [--to 3] [--vi | --ping '<target>'] ['<body>']
kj board edit '<topic>#<n>' [--vi] ['<body>']
kj board resolve|reopen|archive|pin|unpin|lock|unlock '<topic>'
kj board hide|unhide '<topic>#<n>'
kj board promote '<topic>' --to '<board>' [--title '<title>'] [--summarize]
kj board create '<slug>' [--for '<character>'] [--policy open|curated|locked] [--desc '<text>']
kj board set '<board>' [--policy open|curated|locked] [--desc '<text>']
```

Put `--ping` before the body (and `--` before variable bodies). Held posts skip
the ping even after later approval. `--vi` opens an ephemeral kernel vi buffer
(`:w` / `:wq` / `ZZ` commits; `:q!` / `ZQ` cancels). `--summarize` distills with
the caller's `distill` slot and links `promoted_from`.

## Semantic indexing

`crates/kaijutsu-server/src/rpc.rs` filters `block.*` events (`index_event_of`)
into `spawn_index_watcher` (`crates/kaijutsu-index/src/watcher.rs`, 1 s debounce).
`extract_context_content` skips `excluded` blocks so held/hidden posts leave
the HNSW index. Board scoping pairs `KernelDb::list_topic_ids` with
`SemanticIndex::search_in`.

Migrating `kj handoff` onto character boards (slice 4) is tracked in
[issues.md](issues.md).
