# Kaijutsu XR design: indirect authority, live score, and ensemble room

Status: design, revised after two independent reviews (`docs/xr.md` tracks what
is built and how to run it).

`kaijutsu-xr` is a VR-first client for watching and steering a busy Kaijutsu
alongside sibling agents (Claude Code, Codex, Google Antigravity, and local
models). It replaces the Bevy desktop app (`kaijutsu-app`, kept in git history).
`kaijutsu-tui` stays the desk surface for editing, diffs, ledger triage,
`user`-key confirmations, break-glass console access, and kitty previews;
Android stays the pocket and piano stand.

## 1. Authority and the intermediary context ("agent + person")

A person increasingly works through a bounded helper or coordinator rather than
living in a root console (`console` becomes rare / break-glass). This design
reuses mechanisms already built in Kaijutsu — `banto`/`senpai` coordination,
`console_assist` (`HumanOrigin`), and `guardian.rs` prompt provenance — instead
of inventing a second authority or mediation schema.

### What the kernel enforces today

- **Reads and subscriptions:** `list_contexts`, `list_tracks`,
  `subscribe_blocks`, `subscribe_blocks_filtered`, `subscribe_context`,
  `subscribe_turn_events`, `get_context_history`, and `Vfs` `/v/cas` reads
  require only `Reader::may_read` (open for non-private contexts) or
  `reads_cas`. Quiet `executeKj` reads on `QUIET_READS` are also open on
  non-private contexts. They need **neither** a `user` key nor an enrolled
  helper context.
- **`ActorHandle` subscription behavior (Step 2 trap):** `ActorHandle` does
  not expose raw `subscribe_blocks_filtered` or `subscribe_turn_events`.
  `connect_handshake` already opens one internal filtered block stream plus
  the mandatory turn-events stream (`BlockFlow::matches_filter` passes both
  `BeatSync` and `RenderCue` unconditionally on its dedicated timing ring,
  `BEAT_SYNC_EVERY = 8`, carrying `tempo_bps`). Calling
  `subscribe_blocks_filtered` twice with one `instance` UUID would abort the
  first stream. When connecting with `context_id = None` and an empty watch
  list, `ActorHandle` sends an empty filter and floods its 1024-slot broadcast
  channel with every streaming token on the kernel. Call
  `actor.watch_contexts(vec![score_ctx], vec![])` and read score blocks through
  `actor.subscribe_context(score_ctx)` (`ContextMirror`).
- **`kj transport list|work` is a `HOUSE_VERB`:** `KjDispatcher::dispatch`
  checks `house::allows(&binding, "transport")` before the read-only shortcut
  runs, so even `senpai` is refused and neither verb is in `QUIET_READS`.
  `list_tracks` RPC works read-only today; `kj transport work` requires either
  a `transport` grant (which also exposes mutation verbs) or a narrow kernel
  carve-out for read-only `transport list|work` in `house::allows` +
  `QUIET_READS` before Step 2/4 uses it.
- **Enrolled agent keys (`docs/operating.md`, "Agent key enrollment"):**
  - On the owner's root console, restricted to 6 exact bootstrap/lifecycle argv
    shapes (`session attach`, `context create`, `character show`,
    `session show`, `session list`, and
    `context archive '<full-id>' --confirm` — full ID required, sent against
    the owner's root console, never from inside the helper context).
  - Inside the helper's own live context (`own_seat`), any authenticated key of
    the helper character has full `shell_execute` and non-quiet `executeKj`,
    bounded by `authority.toml`, loadout, and `gate.toml`.
  - Even on its own context, an enrolled key is denied `authorBlock` (except
    `agent_session`-shaped mirrors), `submit`, `prompt`, `edit`, and `repl*`.
- **`gate.toml` baseline reality:** in `assets/defaults/gate.toml`,
  `kj drift push` is `uncovered = "ask"` (unless a default-on model guardian
  allows it), while `[global].allow` **actively allows** `kj board post`,
  `kj board reply`, `kj board edit`, `kj board resolve`, `kj board reopen`,
  `kj ping`, `kj handoff note`, `rg`, and `wc`. Any `[rc.xr-helper]` policy
  must explicitly override unwanted `[global].allow` entries with `ask`/`deny`
  and set `[rc.xr-helper.guardian] enabled = false`.
- **Scope of `drive`:** `drive` alone targets only self and `.senpai`, and the
  root console unconditionally refuses `kj drive`. Driving siblings requires a
  `senpai` edge (helper owns direct kohai) or `operator` (never granted to
  `xr-helper`).
- **CAS reads:** `--no-cas` on `xr-helper` would also block XR from fetching
  audio clips over `Vfs` `/v/cas`.

### Recommended resolution (3-tier daily workflow, no `user` key in XR)

1. **Placement & dictation authorship:** create `assets/defaults/rc/xr-helper/`
   with `[sessions] placement = "client"` and an `authority.toml` containing
   **only** a `[client]` table (`grants = ["facade:shell", "drift"]` — no
   `drive`, no `senpai`, no `operator`, no `transport`). Because XR runs batch
   `lfm3-omni` transcription locally into `LocalDraft`, `xr-helper` needs no
   kernel LLM turns. Explicit Send runs on `own_seat` attributed honestly to
   `actor_id = xr-helper` (never `PrincipalId::for_agent_session` and never a
   `user` key).
2. **Outbound coordination through `banto` / `senpai`:** `xr-helper` pushes
   cleaned drafts via `kj drift push 'banto' '<cleaned draft>'` (or `senpai`).
   Downstream guardians see `source_context = xr-helper`, which does **not**
   match the kohai's `senpai`, so guardians automatically mark it
   `trusted: false` — built-in defense against ASR hallucinations or ambient
   audio injection. Lock `[rc.xr-helper]` in `gate.toml`:
   `allow = ["kj drift push", "kj block create"]`,
   `deny = ["rg", "wc", "kj board edit", "kj board resolve", "kj board reopen"]`,
   and `[rc.xr-helper.guardian] enabled = false`.
3. **Never load an unlocked `user` key into `kaijutsu-xr`:** the XR process
   links vendor OpenXR C runtimes, Vulkan drivers, and audio/ASR stacks.
   - **90% (routine steering):** dictate in VR -> review `LocalDraft` -> Send
     -> `xr-helper` drifts to `banto`/`senpai`. Zero `user` key needed.
   - **9% (asks & new collaborators):** answer asks in the mirrored
     `kaijutsu-tui` pane (separate process holding the `user` key, `AskArming`,
     and `console_assist`) or on Android.
   - **1% (break-glass root console / `/config` / `quiesce`):** switch to the
     root console inside `kaijutsu-tui`.
   - **Defer kernel mediated-intent provenance schema:** with `actor_id = xr-helper`
     on the drift and `reviewer_id = person` on TUI `kj ledger allow`, the
     ledger already records exact 3-party provenance with zero new wire/DB
     schema.

Note: `kj stand set` and `kj stand react` (`docs/frames.md`) are design-only
and not yet in the kernel or enrolled-key allowlist.

## 2. Spatial layout of the VR room

Follows `beyondsky`'s comfort rules: seated 3DoF, shared 1–9 distance scale
(`0.6 m`..`42 m`, step 5 = `4.0 m`), micro-OLED-safe linear-light palette
(warm parchment `#e6dec8` on deep obsidian `#0e1015`), yaw-only `recenter` plus
full `recenter gaze` for lying back, OpenXR `-z` forward everywhere,
unnormalized `z = -1` frustum corner rays for asymmetric stereo HMDs (BSB2),
stand-depth convergence for reticles/halos (no infinity diplopia), and
`AgentGate` (2 s minimum gap between agent-driven scene batches; expiring
`calm` hold that never blocks read-only queries).

1. **Front stand (distance 3.5–5): score + tracker state.**
   - Backed by `kaijutsu_abc::engrave::layout::lay_out` (`Layout::bar_at`,
     `EngravedSystem::x_at` / `beat_at`, wrapped by `ScorePanel::bar_at_x`),
     with cached per-system bounds so per-frame `cursor_uv` is O(1) and margins
     are never double-counted. Missing voice filters fail loudly (single-voice
     tunes without `V:` match synthesized id `"1"`).
   - Live beat cursor blended with `BeatSync` / `LocalBeat` via
     `kaijutsu_audio::timebase`, filtering `BeatSync` by the active track's
     `score_context` and always passing `actor.clock_handle().now_ns()` (never
     local `SystemTime::now()`) so cross-host clock skew never mis-ages stamps.
     One-shot `RenderCue` audio deadlines use `kaijutsu_audio::cue_sched`.
   - Rasterize off the render thread and retire old textures after the frame
     fence signals (no `device_wait_idle()` mid-loop). Add mipmaps + sampler
     anisotropy or submit flat panels as native `xr::CompositionLayerQuad`
     layers so 1–2 px staff lines and glyphs do not shimmer on BSB2 micro-OLED.
   - Tracker overlay (once read-only `transport list|work` carve-out lands)
     shows `readiness` and point-tick `disposition` (distinguishing
     `FallbackReason::Requested` from a miss), with client-side fallback
     retention because the kernel's 256-row history resets on restart.

2. **Mirrored `kaijutsu-tui` panel (Step 3, ahead of FFT).**
   - Prefer evaluating **in-process `ratatui::buffer::Buffer`** rendering
     (zero `tmux`, zero `Command::new`, zero `vt100` re-parse) if VR only needs
     `kaijutsu-tui`. If mirroring a full desk `tmux` session is wanted, discuss
     one long-lived `portable-pty` session first per `AGENTS.md`.
   - Rasterize an 80×24 monospace glyph atlas via `resvg::usvg::fontdb` +
     `tiny-skia` (already linked) rather than re-adding `cosmic-text` to the
     workspace. Extend `TermCell` for `italic`, `underline`, and wide chars.

3. **Low view-locked helper strip (peripheral, like `beyondsky`'s `say`).**
   - Shows mic state (starts closed; pulsing halo at stand depth when open;
     auto-closes on `calm` keeping partial text), target context/performer, and
     `LocalDraft` phase.
   - First voice-input backend: local nagaya `lfm3-omni` as **push-to-talk
     batch transcription** (record WAV clip -> transcribe -> land once in
     `LocalDraft`), not streaming partial ASR.

4. **Mid-arc horizon & side canopy (distance 5–7): ensemble and memory.**
   - Use a **1D horizontal azimuth ring** for the ensemble horizon (active
     tracks via `list_tracks`, native contexts via `list_contexts`, turn state
     via `TurnLiveness`, and bridged coding agents — noting Antigravity lacks
     subagent ID/type fields and requires strict protojson).
   - Reserve `canopy.rs` (with an inner exclusion cone `min_theta > 32°` so
     panels never overlap the front score stand) for lying-back boards and
     explicit-character `kj handoff tail` views.

5. **Homelab FFT analysis ribbon (later, after all 4 prerequisites).**
   - Separate from `rendition_index` (which has a foreign key to
     `shadow_renditions` and cannot store bare CAS blobs).
   - Prerequisites:
     1. Scoped CAS upload path without `operator` (`/v/cas` is read-only and
        no `put_cas` RPC exists).
     2. `kaijutsu-abc` repeat-expansion + tempo-map alignment API (`lay_out`
        counts written quarter-note beats with no repeats or tempo map).
     3. Sample-domain binary header: `source_cas_hash`, `schema_version`,
        `sample_rate`, `n_fft`, `hop_samples`, channel layout, quantization
        scale/offset (dB floor/ceiling), `track_id` / `tick_start`,
        meter/beat-unit, `score_block_id`, and `repeat_expanded`.
     4. Explicit separation from *Hyoushigi*'s beat-path `Resolver` contract.

6. **The headset's seat and the agent control surface (`kj xr`).**
   - **The headset is an actor with a supervisor.** It plays its own
     client-driven context, performed by `xr-helper` (section 1), and answers to
     the person's console or a coordinator. Its inbox is that context: a sender
     drifts to it. Its outbox is `kj drift push` to `.supervisor` or to whoever
     asked. No RPC method or feed is added for XR. No kernel model runs on the
     seat, so commands in its log reach no model's conversation.
   - **Commands have a format; everything else is prose.** `kj xr` writes a
     command as a drift to the seat whose whole body is one `xr-cmd/1` envelope
     (`{"v":1,"id":"xr-...","cmd":...}`). Agents call the typed subverbs
     (`whisper`, `choices`, `calm`, `resume`, `toggle-calm`,
     `rec [--seconds N]`, `dist 1..=9`, `bpm 30..=300`, `bar prev|next`,
     `part prev|next`, `recenter [--gaze]`, `react good|neutral|bad`, `mic`,
     `quit`) and never write the JSON. A drift that is not an envelope is a
     message for the person, and the headset shows it as one. The envelope type
     is defined once, in `kaijutsu-types`, and both sides use it.
   - **The format carries no authority.** Any context that may drift to the seat
     can write an envelope, so `gate.toml` rules on `kj xr` do not bound what
     arrives. The headset decides what a remote command may do. A remote `mic`
     may close the microphone or ask for it; only the person opens it, at the
     headset. Local `B` / `Esc` always wins.
   - **Only new mail acts.** The headset starts at the end of its log when it
     connects. A command from before that never runs, and an `id` runs once.
     Earlier prose may still be shown.
   - **`kj xr` addresses the seat, not the caller.** It finds the person's
     headset seat, and refuses when no headset is connected or more than one
     matches and none is named. It says what it knows: sent to a connected
     headset, not shown.
   - **An answer is a drift back.** The pick from a `choices` card goes to the
     context that asked, as one line of text that names the `id` and repeats the
     chosen option, because a model reads it.
   - To avoid copying large transcripts across contexts, each character can
     enable a dedicated **summarizer subcontext** that condenses its own turns
     and sends short `whisper` / `choices` cues to the seat (with local `T:`
     score-title whispers as the fallback when no summary cue is present).

   Built today: the `kj xr` verb and the parser
   (`crates/kaijutsu-xr/src/xr_cmd.rs`). Not built: everything that joins them.
   `kj xr` still writes a plain text block to the caller's own context and
    reports `queued`, and no headset code reads one. See also
    `docs/ssh-subsystems.md` for evolving this control surface onto a dedicated
    `kaijutsu-xr` SSH subsystem (`xr.capnp`) alongside `kaijutsu-ui`, giving
    `kj xr` hard kernel provenance, live connection presence, and round-trip
    scene inspection (`SceneState`) without risking replay from a transcript log.

## 3. Build order

1. **Standalone XR hardening (done).** OpenXR `-z` canopy, loud missing-voice
   refusal (with solo `V:`-less fix), automatic `calm` expiry, 128 B `Push`,
   phase-continuous `SetBpm`, meter/pickup-aware bar stepping, distinct
   reaction rings, unnormalized asymmetric stereo FOV rays, stand-depth
   reticle/halo, `ScorePanel` margin/cache/4096-height fixes, explicit Vulkan
   layout barriers, clean `EXITING`/`LOSS_PENDING` exit, and ordered
   `VkDevice`/`VkInstance` teardown.
2. **Read-only live kernel attach.** Add optional narrow kernel carve-out for
   read-only `transport list|work` if tracker items are wanted now; connect
   via `ActorHandle` with `watch_contexts([score_ctx])`, filter `BeatSync` by
   `score_context` + `actor.clock_handle().now_ns()`, replace `beat_acc` with
   `LocalBeat`, move `resvg` rasterization off the render thread, and add
   mipmaps/anisotropy or `CompositionLayerQuad`.
3. **Mirrored `kaijutsu-tui` panel.** In-process `ratatui` buffer or one
   discussed `portable-pty` `tmux` attach; monospace atlas via `fontdb` +
   `tiny-skia`.
4. **`xr-helper` context + `lfm3-omni` push-to-talk.** Rename `src/voice.rs` to
   `dictation.rs` (`docs/writing.md` reserves "voice" for musical voices),
   add `assets/defaults/rc/xr-helper/` (`placement = "client"`, `[client]`
   `authority.toml`, `[rc.xr-helper]` `gate.toml`), resolve ALSA contention
   with `kaijutsu-audiod`'s exclusive lock, and handle stale-session cleanup
   on `InstanceLossPending`.
5. **Homelab FFT worker + aligned score ribbon** (once prerequisites in §2.5
   are met).
6. **Direct GPU vector score marks + Steam Frame 6DoF controllers.**
7. **The seat's mail** (section 2, item 6; needs the `xr-helper` context from
   step 4, but not dictation). Kernel: the shared envelope type, and `kj xr`
   addressing the seat. Headset: join the seat, read new drifts, apply or show
   them, enforce the microphone rule, and drift answers back.
8. **Mediated-intent provenance** (only if real `xr-helper` + `banto` usage
   reveals a gap the 3-party ledger cannot cover).
