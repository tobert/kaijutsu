# kj — kernel command interface

Use kj to work with the kernel from the shell.

Get oriented with `kj whoami` (who and where you are) and
`kj context list --senpai .` (who answers to you). Read help only for the
verb you are about to use:

- `kj <command> --help` lists a command's subcommands (or `kj <command> help`).
- `kj <command> <subcommand> --help` lists its arguments and flags.

A `<ctx>` argument takes `.` (this context, the default), `.parent`, `.senpai`
(the context this one answers to), a chain of those (`.parent.senpai`), a
label, or a hex prefix of an id. Single-quote ids, labels, and placeholders.
A root console has no senpai.

## Commands

### Contexts

```
whoami          who you are, where, and whom you answer to
context (ctx)   make, list, inspect, switch, rotate, archive contexts; set senpai
fork            fork this context into a child; stays on the parent
stage           exclude blocks from model hydration; commit a staged fork
attach          attach to a context and run its rc attach lifecycle
workspace (ws)  group host paths and bind them to contexts
preset          fork presets: what a child copies
```

### Work across contexts

```
drift           send text to another context, or distill one into another
wait            wait for a turn, shell operation, ask, or kaish job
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
cas             content-addressed storage: put, get, ls, info, rm, read log
cache           prompt-cache breakpoints on the current context
tool            list bound tools; load them into a context's requests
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
alias           short names for a backend and model
embedding       semantic index model
price           what a model's tokens and a provider-billed call cost
```

### Music and media

```
transport       a track's beat clock and tempo
play            play a sample now, or place it on a track
midi            MIDI device profiles; send raw MIDI to a device
audio           audio node devices, kept MIDI or PCM, and beat detection
xr              headset cues
```

### Kernel administration

```
ledger          answer asks; list standing rules and rc lifecycle runs
binding         a context's loadout: the capabilities it holds
rc              lifecycle scripts under /config/rc
config          read or reset files under /config/kernel and /config/client
system          kernel status and processes; quiesce and resume new turns
council         build this context's council contexts
gate            inspect guardians, validate gate.toml, replay judge evidence
mcp             external MCP servers: list, reload, restart
hook            the broker's hook tables
policy          per-call limits for a registered tool instance
db              back up the kernel database; checkpoint its WAL
```
