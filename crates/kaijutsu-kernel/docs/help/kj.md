# kj — kernel command interface

Start with `kj whoami` and `kj context list --supervisor .` (who answers to you).
Use `kj <verb> --help` for subcommands and `kj <verb> <subcommand> --help` for flags.

For `<ctx>` use `.` (default), `.parent`, `.supervisor`, a chain like `.parent.supervisor`,
a label, or a hex id prefix. Single-quote ids, labels, and placeholders.
A root console has no supervisor.

## Commands

### Contexts

```
whoami          who you are, where, and whom you answer to
context (ctx)   make, list, inspect, switch, rotate, archive contexts; set supervisor
fork            fork this context into a child; stays on the parent
stage           exclude blocks from model hydration; commit a staged fork
attach          attach to a context and run its rc attach lifecycle
workspace (ws)  list visible projects and path groups; operators configure access and exports
preset          fork presets: what a child copies
```

### Work across contexts

```
drift           send text to another context, or distill one into another
wait            wait for work, asks, messages, or a timer
watch           watch files; changes join the next prompt
drive           start one autonomous turn on a context
ping            wake another context for a turn soon
interrupt       stop a turn without auto-resume
handoff         leave and read handoff notes
board           shared topic boards
roster          post your status; list who is around
cc              list live Claude Code sessions; send one a message
session         bind an agent session to its context
```

### Blocks and files

```
block           read, append, and edit blocks (1-indexed lines)
shadow          describe an image block; list shadows
search          regex search across blocks
skill           list guides; read one by name or URI
diff            diff a kernel file against disk, a file, or history
vi              kernel-owned vi editor sessions
vfs             VFS snapshot listings and activity totals
artifact        revision-scoped private artifacts (put, get, update, share, keep)
cas             content-addressed storage (put, get, ls, info, rm, log, gc)
cache           prompt-cache breakpoints on the current context
tool            search, show, and load bound tools
cp              copy a file between VFS paths
doc             kernel documents of every kind
swap            keep or discard a recovered file buffer
```

### Models and characters

```
models          list providers, their models, and aliases
synth           synthesize context keywords; inspect the semantic index
kaish           print the kaish language primer
character       who a name resolves to, its model, and media slots
backend         LLM endpoints and the models on each
catalog         audit stored models, limits, character bindings, and prices
alias           short names for a backend and model
embedding       semantic index model
price           token and provider-billed call costs
decide          plan and score offline; inline inputs can enter history or the approval ledger
```

### Music and media

```
transport       a track's beat clock and tempo
play            play a sample now, or place it on a track
midi            MIDI inventory (listen); device output requires separate authority
audio           devices and notes (listen), offline WAV (render); other actions require house
xr              headset cues
```

### Kernel administration

Changing kaijutsu itself asks a person; rerun the command after the allow.

```
actor           suspend, wake, and retire managed workers
ledger          answer asks; list standing rules and rc lifecycle runs
binding         a context's loadout: the capabilities it holds
rc              lifecycle scripts under /config/rc
config          read or reset files under /config/kernel and /config/client
system          kernel status and processes; quiesce and resume new turns
council         build this context's council contexts
gate            guardians, gate.toml checks, replay judge evidence
mcp             external MCP servers: list, reload, restart
hook            the broker's hook tables
policy          per-call limits for a registered tool instance
db              back up the kernel database; checkpoint its WAL
```
