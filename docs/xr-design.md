# Kaijutsu XR design: indirect authority, live score, and ensemble room

Status: design, revised after adversarial review (`docs/xr.md` tracks what is
built and how to run it).

`kaijutsu-xr` is a VR-first client for watching and steering a busy Kaijutsu
alongside sibling agents (Claude Code, Codex, Google Antigravity, and local
models). It replaces the Bevy desktop app (`kaijutsu-app`, kept in git history).
`kaijutsu-tui` remains the desk surface for editing, diffs, ledger triage,
break-glass console access, and kitty previews; Android remains the pocket and
piano stand.

## 1. Authority and the intermediary context ("agent + person")

A person increasingly works through a bounded helper or coordinator rather than
living in a root console (`console` becomes rare / break-glass). A VR helper
and a coordinator driving many agents share the same shape: the person speaks
or gestures to an intermediary context, the intermediary cleans up and clarifies,
and downstream contexts receive an intentional, bounded handoff.

### What the kernel enforces today (grounded, no assumptions)

- **Reads and subscriptions:** `list_contexts`, `list_tracks`,
  `subscribe_blocks`, `subscribe_blocks_filtered`, `subscribe_context`,
  `subscribe_turn_events`, `get_context_history`, and `Vfs` `/v/cas` reads
  require only `Reader::may_read` (open for non-private contexts) or
  `reads_cas`. Quiet `executeKj` reads on `QUIET_READS` are also open on
  non-private contexts. They do **not** require a `user` key or an enrolled
  helper context.
- **Filter widening caveat:** `filtered_subscribe_pattern` widens any filter
  other than lone `[RenderCue]` or lone `[BeatSync]` to `"block.*"`. Subscribe
  to `BeatSync` and `RenderCue` on two separate streams. Note that `BeatSync`
  emits every 8 beats (`BEAT_SYNC_EVERY = 8`) with `tempo_bps` (not `bpm`).
- **Enrolled agent keys (`docs/operating.md`, "Agent key enrollment"):**
  - On the owner's root console, an enrolled key is restricted to 6 exact
    bootstrap/lifecycle argv shapes (`session attach`, `context create`,
    `character show`, `session show`, `session list`, and
    `context archive '<full-id>' --confirm` — full ID required, targeted at
    the owner's root console, never from inside the helper context).
  - Inside the helper's own live context (`own_seat`), **any** authenticated key
    of the helper character has full `shell_execute` and non-quiet `executeKj`
    (including `kj transport work`, `kj transport list`, and `kj handoff tail`
    with explicit character names), bounded only by `authority.toml`, loadout,
    and `gate.toml`.
  - Even on its own context, an enrolled key is **denied** `authorBlock` (except
    `agent_session`-shaped mirrors), `submit`, `prompt`, `edit`, and `repl*`.
- **Host-only authority file (`docs/character-authority.md`):**
  `<config-root>/rc/<character>/authority.toml` (named for the character, not
  `rc_dir`). Because `xr-helper` does not exist yet, introducing it also
  requires `assets/defaults/rc/xr-helper/` (`rc.toml` choosing native vs
  `placement = "client"`, plus `create/` scripts) and explicit `gate.toml`
  rules.
  - Note: `authority.toml` has **no** separate "read-only board/context"
    capability names — those reads are ungated.
  - `facade:shell` projects writable `builtin.shell`; `kj drift push` checks
    only `drift`; `kj board post` on an open board needs no capability at all.
    Without `gate.toml` rules, a native helper model turn could send drifts or
    board posts autonomously.
  - `drive` alone targets only self and `.senpai`, and the person's root
    console unconditionally refuses `drive`. Driving sibling contexts under
    the root console requires either a `senpai` edge (helper owns direct
    kohai) or `operator` (which we do not grant `xr-helper`).
  - `reads_cas` gates `Vfs` `/v/cas` reads: turning it off with `--no-cas`
    blocks XR from reading audio clips over `Vfs`.

### Three design decisions to settle before helper-context code (Step 4)

1. **How cleaned dictation lands in `xr-helper`:** `authorBlock` as the person
   is denied without a `user` key. Choose one explicitly:
   - own-seat `kj block create` authored by `xr-helper` (clearly labeled as
     helper-recorded dictation, not direct `user`-key authorship),
   - a `session_mirror` block authored under `PrincipalId::for_agent_session`,
   - or explicit `user`-key confirmation from TUI/Android (or an opt-in
     elevated key held outside the helper context).
2. **How outbound coordination is bounded:** do **not** put `drive` in
   `xr-helper` expecting it to reach arbitrary siblings. Either give
   `xr-helper` its own direct kohai under `senpai`, restrict outbound writes
   to confirmed `drift` via `gate.toml` rules, or escalate sibling drives to
   a coordinator/person surface.
3. **Where mediated-intent confirmation lives:** while `kaijutsu-xr` holds only
   an enrolled agent key, it **cannot** mint a confirmation receipt signed by
   the person's `user` key. Either confirmation happens on a second `user`-key
   device (TUI — including mirrored inside VR — or Android), or the XR app
   carries a separately unlocked `user` key strictly for confirmation prompts.
   Never forge `principal_id`, and keep `TurnOrigin::Interactive`
   (`prompt`/`submit`) distinct from `kj drive` (`TurnOrigin::Autonomous`,
   `principal_id = caller.inv.actor_id`).

### Proposed future provenance record (Step 7)

Once real helper and coordinator sessions expose concrete friction, add an
optional, kernel-verified mediation record alongside `principal_id` and
`actor_id` (`docs/approval-identity.md`): helper `source_context`, confirmed
`draft_block_id`, and the confirming person's `user`-key receipt. Guardians and
UI surfaces then display three distinct provenances:

1. direct person input (`user` key at target, `TurnOrigin::Interactive`),
2. person-confirmed mediated input (`actor` + confirming person + draft ref),
3. autonomous agent input (`TurnOrigin::Autonomous`).

Note: `kj stand set` and `kj stand react` (`docs/frames.md`) are **design-only**
and not yet built or in the enrolled-key allowlist. Define their exact scope
before wiring them.

## 2. Spatial layout of the VR room

Follows `beyondsky`'s comfort rules: seated 3DoF, shared 1–9 distance scale
(`0.6 m`..`42 m`, step 5 = `4.0 m`), micro-OLED-safe linear-light palette
(warm parchment `#e6dec8` on deep obsidian `#0e1015`), yaw-only `recenter` plus
full `recenter gaze` for lying back, OpenXR `-z` forward everywhere, and
`AgentGate` (2 s minimum gap between agent-driven scene batches; expiring
`calm` hold that never blocks read-only queries).

Four spatial layers:

1. **Front stand (distance 3.5–5): score + tracker state.**
   - Backed by `kaijutsu_abc::engrave::layout::lay_out` (`Layout::bar_at` for
     bar lookup, `EngravedSystem::x_at` / `beat_at` for cursor & tap mapping,
     wrapped by `ScorePanel::bar_at_x`). Missing voice filters fail loudly and
     never substitute another part.
   - Live beat cursor blended with `BeatSync` / `LocalBeat` via
     **`kaijutsu_audio::timebase`** (free-running phasor, back-dating, stale
     rejection). One-shot `RenderCue` audio deadlines and WAV validation use
     `kaijutsu_audio::cue_sched`.
   - Tracker overlay reads `kj transport work`: in-flight `readiness`
     (`queued` / `running` / `ready` / `failed`) and point-tick
     `disposition` (`committed` / `cancelled` / `superseded` / `fallback`,
     distinguishing `FallbackReason::Requested` from a miss). Because the
     kernel's 256-row history is process-local and wiped on restart, XR retains
     observed fallbacks client-side while connected so later commits do not
     hide them.
   - (`planned` and `open` ahead-of-playhead spans from `docs/frames.md` are
     future work — not emitted by `kj transport work` today.)

2. **Mirrored `tmux` TUI pane (`term_slot` + `cosmic-text`, ahead of FFT).**
   - Floats the real `kaijutsu-tui` inside VR for editing, diffs, ledger asks,
     `user`-key confirmations, and break-glass console access. (Any new
     `Command::new` path for `tmux` will be discussed per `AGENTS.md`.)

3. **Low view-locked strip (peripheral, like `beyondsky`'s `say`): helper strip.**
   - Always answers three questions in words and shape, not color alone:
     - Is the mic open? (Starts closed; pulsing halo when open; auto-closes on
       `calm` keeping partial text.)
     - Which context/performer receives the next confirmed action?
     - What is the draft/delivery state? (Reuses `kaijutsu_client::local_draft::LocalDraft`.)
   - First voice-input backend: local nagaya `lfm3-omni` as **push-to-talk
     batch transcription** (record clip -> transcribe -> land once in
     `LocalDraft`), not streaming partial ASR, because `lfm3-omni` reads whole
     `audio/wav` objects today. Swappable to Gemini/OpenAI once checked.

4. **Mid-arc horizon & side canopy (distance 5–7): ensemble and memory.**
   - **Ensemble horizon:** one stable bearing per active track (`list_tracks`),
     native Kaijutsu context (`list_contexts`), or bridged coding agent
     (Claude Code, Codex, Google Antigravity — noting Antigravity mirrors lack
     subagent ID/type fields and require strict protojson). Track live turns
     via `TurnLiveness` fed by `subscribe_turn_events` + `list_contexts`.
     Merge bursts into one calm update per item per frame; respect `AgentGate`
     (2 s minimum gap) for agent-initiated layout changes.
   - **Boards & handoffs (canopy):** board posts and explicit-character
     `kj handoff tail` views alongside CAS artifact previews.

5. **Woven beneath/behind the score (later): homelab FFT analysis ribbon.**
   - Derived audio analysis artifacts (not context-shadow `rendition`s:
     `rendition_index` has a foreign key to `shadow_renditions` and cannot
     store bare CAS blobs).
   - Prerequisites before building:
     1. A scoped CAS upload path for the homelab worker (`kj cas put`
        requires `operator`, and `/v/cas` is read-only with no `put_cas` RPC).
     2. A `kaijutsu-abc` repeat-expansion + tempo-map alignment API (`lay_out`
        counts written quarter-note beats with no repeat expansion and no tempo
        map today, so a single scalar BPM cannot align real performed audio).
     3. A complete binary header: `source_cas_hash`, `schema_version`,
        `sample_rate`, `n_fft` and `hop_samples` (in samples, not ms),
        channel layout, quantization scale/offset (dB floor/ceiling),
        `track_id` / `tick_start`, meter/beat-unit, `score_block_id`, and
        `repeat_expanded` flag.
     4. Explicit separation between offline batch FFT computation and
        *Hyoushigi*'s beat-path `Resolver` contract (`docs/time.md`).

## 3. Input progression

- **Current hardware:** Bigscreen Beyond 2 (BSB2 via Monado/OpenXR or
  SteamVR), 3DoF head tracking, keyboard, gamepads / 1st-gen Steam Controller
  in gamepad mode (`gilrs`).
- **Near term:** push-to-talk batch voice input (`lfm3-omni`), plus gamepad +
  3DoF gaze targeting on score bars (`ScorePanel::bar_at_x`) and horizon lanes.
- **Later:** Steam Frame controllers (6DoF pointing and direct panel moves).

## 4. Build order (revised)

1. **Harden `kaijutsu-xr` standalone bugs (done).** OpenXR `-z` forward in
   `canopy.rs`, loud refusal on missing `--voice`, automatic `calm` expiry,
   `Push` strictly 128 B, phase-continuous `SetBpm`, meter-aware bar stepping,
   distinct reaction ring colors, and `calm` check on `SendDraft`.
2. **Read-only live kernel attach.** Connect via `kaijutsu-client::ActorHandle`
   (no `xr-helper` context or `own_seat` needed yet): `list_tracks`,
   `list_contexts`, two separate `subscribe_blocks_filtered` streams
   (`BeatSync` and `RenderCue`), `subscribe_turn_events` + `TurnLiveness`, and
   `score-<track>` live score updates (rasterize off the render thread to
   avoid stalling the HMD).
3. **Mirrored `tmux` TUI pane (`term_slot` + `cosmic-text`).** Gives VR
   editing, diffs, ledger triage, `user`-key confirmation, and break-glass
   console access before building voice forwarding or FFT.
4. **`xr-helper` ephemeral context + `lfm3-omni` push-to-talk.** Settle the
   three authority decisions in §1, create `assets/defaults/rc/xr-helper/`
   (`rc.toml`, `create/`, `authority.toml`, `gate.toml`), decide ALSA vs
   PipeWire mic ownership alongside `kaijutsu-audiod` (which takes an
   exclusive ALSA lock today), and add crash/stale-session cleanup on
   `InstanceLossPending`.
5. **Homelab FFT worker + aligned score ribbon.** Once all four prerequisites
   in §2.5 are met.
6. **Direct GPU vector score marks + Steam Frame controllers.**
7. **Mediated-intent provenance (kernel + guardian).**

## 5. Open risks

- **Audio capture contention:** `kaijutsu-audiod` opens ALSA directly with an
  exclusive lock file; decide whether XR captures via PipeWire on a separate
  device or shares an input daemon.
- **Stale score/audio overlay:** never draw an FFT ribbon over a score revision
  whose `score_block_id`, `onset_beat`/`tick_start`, or `source_cas_hash` does
  not match.
- **BSB2 frame budget:** add `beyondsky`-style GPU pass timing once the TUI
  billboard, ensemble horizon, and FFT ribbon share the frame loop.
- **Dense fleet comfort:** cap simultaneous ripples, soften marker luminance on
  micro-OLED, and group inactive contexts at far distances.
