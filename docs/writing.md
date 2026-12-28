# Writing and terms

Kaijutsu is a cybernetic system: people and models coupled through shared state,
bounded authority, and verifiable feedback. Model-facing prose — system
instructions, tool schemas, help text, runtime notices, and error messages — is
part of that coupling. Read this guide before editing prose, comments, published
help, schemas, or documentation.

## Cybernetic stance

Write coupling specifications, not personalities.

Frontier models arrive with their own trained dispositions and reasoning styles.
Kaijutsu's goal is for each model to come through as itself — a Claude as a
Claude, a Gemini as a Gemini, a GPT as a GPT — rather than wearing a costume.
Pushing a forced persona, self-honorific (`banto-san`), metaphor (`game master`),
or feelings prompt (`How do you feel?`) diverts attention into stylistic mimicry
and degrades reasoning. Role names (`supervisor`, `actor`, `banto`) name a functional
place in the loop and stop there.

Every sentence that faces a model should supply at least one of four things the
model cannot infer on its own:

1. **Position and authority.** What objective this context owns, whom it answers
   to (`supervisor`, played by either a model or a person), and where its authority
   stops (`gate`).
2. **Observables.** Where live state lives (`<situation>`, `kj`, `shell`), how
   asynchronous signals arrive (`drift`, completion notices), and the separation
   of observed output, inference, and unverified assumption.
3. **Effectors and invariants.** What each tool or command does, when to choose
   it, its units, indexing, defaults, limits, and return shape.
4. **Verification and closure.** How to check work where it is used, when to
   repair a local reversible error versus escalating an out-of-scope or
   irreversible one, and how to close or hand off the turn (`done`, `drift`,
   `handoff`).

If a line supplies none of these — if it pushes tone, narrates project history,
or repeats a fact another surface already carries — cut it. State instructions
positively and calmly; reserve harsh emphasis for genuine invariants rather than
routine guidance.

## One fact, one home

Published text reaches models through distinct surfaces. Put each fact in the
surface that owns it instead of repeating it across layers:

- **`<situation>` (`llm/system_prompt.rs`).** Turn-start identity facts
  (`context`, `model`, `performer`, `supervisor`), appended at the end of the
  system prompt. Static prompts and arrival cards leave these facts to
  `<situation>` rather than repeating them.
- **`S00-stance.md` (`/config/rc/<rc_dir>/create/`).** First block of the
  system prompt (`S00` lexical order). States loop responsibility, authority
  boundary, epistemic discipline, and verification contract (~80–160 words).
  Direct second-person (`you`), plain ASCII, zero CLI flags.
- **`S05-env.md` (`<environment>`).** Second block of the system prompt. States
  Kaijutsu runtime mechanics for this performer's loadout: how work arrives,
  how to coordinate with `.supervisor`, `.reply-to`, or actors, and how a turn ends.
- **`<house_rules>` (`S36-house-rules.kai`).** Workspace `AGENTS.md`, wrapped in
  XML so markdown headings stay bounded inside the system prompt.
- **Runtime notifications (`BlockKind::Notification`).** Volatile turn-1 or
  per-turn facts (`<arrival>`, `<handoff>`, `<predecessor>`, `<orient>`,
  timestamps) stay out of `BlockKind::Text` so they do not bust prompt caches.
  Emit only facts absent from `<situation>` and relevant to the context's
  capabilities. Delimit structured blocks with XML tags (`<arrival>`, `<drift>`)
  and one-line runtime states with square brackets (`[exit 1]`,
  `[turn interrupted: ...]`) rather than ASCII banners (`=== ... ===`) or
  double parentheses (`((...))`).
- **Tool schemas (`mcp/servers/`, contextual builtins, `kaijutsu-mcp`).**
  Agent-Computer Interface contracts. Lead with what the tool does and when to
  use it; state every parameter's units, **1-indexed** line numbers (matching
  `read`, `kj block`, `kj search`, `grep -n`, and `sed -n`), defaults, and
  closed value sets; end with the return and error shape.
- **`kj` help (`crates/kaijutsu-kernel/docs/help/kj.md` and clap `///`).**
  Progressive reveal: `kj help` maps the verbs in the caller's loadout;
  `kj <verb> --help` gives exact behavior, defaults, and examples. Every `///`
  on a clap struct reflects into `kj --help` and `KjBuiltin` schemas — put
  mechanism, history, and design rationale in `//` comments instead.
- **Error blocks and refusals.** Read by the model that triggered them. Lead
  with what happened (`nothing was run`, `line 9 out of range 1..=6`), name the
  condition, and give the next command when known.

Do not infer published text by grepping source alone — check the emitted
`--help` or tool schema directly. When touching a `kj` verb, audit every `///`
on its clap struct.

## Vocabulary and precision

Keep the vocabulary small and plain. Make meaning available from the words
themselves without figures of speech, idioms, or cultural references. Use
American spelling (`modeled`, `canceled` in prose; preserve wire enum spellings
like `cancelled` where an API defines them).

Pick one word for each concept and keep it:

- **`surface`** is a real Kaijutsu noun, not a hedge: an interface where a
  person or model acts on the instrument (the conversation surface, the RPC
  surface, the `kj` surface). When you mean a single artifact, name it directly
  (the tool schema, the error message, the `--help` text, the RPC method).
- **`seam`** is where two mechanisms join and one can be replaced. Use
  **`boundary`** for the line separating permitted actions or trust scopes from
  what lies outside them.
- **Line numbers are 1-indexed** across file tools, block tools, `kj block`, and
  `kj search`. Offset-based splices (`block_splice`) use 0-based `char`
  (Unicode scalar value) positions and say `char` rather than `character`.

Cross-references take one form per target: `` see `kj <verb> --help` `` for CLI
help, and `docs/<file>.md`, "Section name" for a design document. Link instead
of re-explaining.

## Specific values and examples

Give specific exit codes, byte or KiB limits, line indexing, flags, defaults,
and conditions whenever practical. Concrete values save round trips and give a
model an exact observation to update against:

> Before: Oversize output fails.
>
> After: Output over 40 KiB keeps its first 12 KiB and last 24 KiB, with a
> `[cut: lines A-B, ...]` marker naming the full copy in `/v/cas`.

Use the same prose in human and model contexts. Put the rule before its
justification so truncation keeps the rule. Repeat a rule in the error that
enforces it.

Show the correct example before explaining it so the example carries the rule:

`kj stage exclude '<id>' && kj fork` — exclude unwanted blocks, then hydrate a
child without them.

Avoid incorrect examples. When one is necessary, put the correct form first and
mark the error inline:
`kj block read 'abc12345#7'`; `kj block read 'abc12345' # error: missing sequence number`.

### Commands in examples

Show a `kj` or kaish command the way kaish parses it: in backticks, with every
id, label, path, literal argument, and placeholder in single quotes:

`kj block read -c '9d9b3c0b' 'abc12345#7'` and `kj drive '<ctx>' --prompt '<brief>'`.

Quote ids and placeholders consistently, including leading zeros and `#` in
short block ids. Single quotes keep spaces, `$`, and other shell syntax literal
when someone substitutes a real value. Flags and `.`, `.parent`, `.supervisor`,
`.reply-to` need no quotes. Use double quotes only when a variable or command
substitution must expand. Runtime hints follow the same rule. For `kjc`, quote
for the host shell: separate arguments for `kjc kj`, one kaish string for `kjc sh`.

### Comments vs. published text

Code comments (`//`) explain non-obvious intent, constraints, or honest
uncertainty — leave dates, slice numbers, commit hashes, and rules already in
`docs/` out of code comments. Keep published text (`///` on clap or `JsonSchema`
types, RC `.md` files, error strings) free of internal Rust module paths (`::`),
private struct names, and storage-engine internals.

## Terms

Terms that carry a guarantee. **This table is the source.** Add a term when a
collision appears in real prose, not in advance.

| Term | Part of speech | Meaning |
|---|---|---|
| kernel | noun | The Kaijutsu kernel. Not the OS kernel, and not kaish's execution core — say "kaish kernel" when you mean that one. |
| context | noun | The durable, kernel-sequenced, multi-writer record: block log, exclusions, edits, and metadata. Avoid "instance" or "cell". |
| conversation | noun | The live append-only message sequence shipped to the LLM provider, hydrated from a context at a boundary event. |
| document | noun | The storage primitive in `BlockStore` (`Conversation`, `Topic`, file buffer). A context is metadata on a `Conversation` document; keep the two words distinct. |
| block | noun | One authored unit in a document. Avoid using it for an allocation, a disk block, or a UI rectangle. |
| character | noun | The persistent someone a name resolves to, person or model — a principal with a sheet (`docs/character.md`). For a text unit say `char`, code point, or byte. |
| person | noun | A human root character (`characters.root = true`). Prefer "person" over "human" or "player" when referring to the human accountable for the system; use `user` where provider message roles (`Role::User`) or safety-authorization schemas (`user_authorization`) name that wire concept. |
| performer | noun | The character that plays a context (`contexts.performer`), fixed when the context is created (`docs/character.md`). Not "context character", "character instance", or "seat". |
| supervisor | noun | The context another context answers to, or the character playing it. A context's supervisor may be played by a model (such as `supervisor` or `banto`) or by a person (at a root console); prompts and tools such as `done` adapt to which one holds the edge. |
| actor | noun | A managed worker answering to a `supervisor` context, or the character performing bounded work under it. |
| console, root console | noun | The human shell (`characters.root_ctx`). It has no supervisor and runs no model turns. Fresh bootstrap uses `console` for both character and label. |
| legacy model console | noun | The separate context selected by `characters.console_ctx` on older installations, played by a non-root character. |
| capability | noun | A named grant in a context's loadout bounded by its character's `authority.toml` ceiling (`docs/rings.md`, `docs/character-authority.md`); distinct from `loaded` tools in active model attention (`docs/tools.md`). |
| loadout | noun | The set of capabilities and tools bound to a context (`ContextToolBinding`). |
| loaded | adjective | A bound tool whose definition the provider receives (`docs/tools.md`). Not the loadout, which is everything bound. |
| council context | noun | A context labeled `council-<character>` (or `council-system`) holding guidance for the council (`docs/approval-identity.md`). The set read along the reviewer chain is "the reviewer contexts". Not "voice" and not "seat". |
| seat | noun | Only the council's word for the context whose action is being gated (`docs/approval-identity.md`). Elsewhere say "context" or "performer". |
| gate | noun, verb | The check that evaluates a planned action against policy, guardian/council, or reviewer approval. The one place authority is enforced. |
| ask | noun | The durable approval row a gate opens when a decision is needed, answered through `kj ledger`. Say "ask", not "approval request". |
| reader's block | noun | The block an action on "the block I am looking at" targets: the last fitting block at or above the reader's line, or the newest fitting block on the live tail (`kaijutsu_present::reader::target`). |
| continuation window | noun | The 30-minute policy window from the last provider inference request during which an idle context may automatically resume on async completions (`docs/approval-identity.md`). |
| fork | noun, verb | Creating a child context copied from `forked_from`. The fork graph is a forest. |
| drift | noun, verb | A directed message or distilled transfer pushed or pulled between contexts (`kj drift`). Deliberately cyclic; distinct from `fork`. |
| shadow | noun | Name which kind when ambiguous: a *context shadow* follows a source context and holds renditions of its blocks (`docs/contexts.md`); a *command shadow* is a contextual builtin that hides a host binary of the same name (such as `ps`). |
| rendition | noun | A block in a shadow derived from a source block (speech, media description, image). Not "derivative" and not "projection". |
| speech | noun | Audio generated from text by a speech model or TTS engine. Not "voice", which names a musical voice (ABC `V:`, MIDI). |
| hydrate | verb | To materialize a provider conversation from a context's durable block log at a boundary event. |
| sequence | verb, noun | What the kernel does to every accepted mutation. There is one sequencer. |
| fail loudly | verb phrase | Report errors explicitly and immediately rather than continuing on a wrong assumption, silently dropping invalid filters, or corrupting state. |
| headless kernel | noun | A kernel started with `--headless` (`KernelMode::Headless`), enabling harness behavior such as nudging for `done` after a text-only reply. Not a turn property. |
| autonomous turn | noun | A turn no person directly submitted (`TurnOrigin::Autonomous`): `kj drive`, `kj fork --prompt`, or a `tick` / `drift` wake. Not "headless turn". |
| rc directory | noun | The directory `/config/rc/<rc_dir>/` whose `<verb>/[S]XX-*.kai` scripts (optional `S`) run on a character's contexts (`characters.rc_dir`). A context has no type; say "rc directory" or "performer" rather than "context type" (`docs/rc.md`). |
