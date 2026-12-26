# Kaijutsu Android

Design and architecture for the native Android client targeting Pixel 11 Pro (`arm64-v8a`) first. Synthesizes Amy's architecture decisions with Astra's *Within earshot* brief (`2026-12-16`).

## Goals and invariants

The phone client is another way into a conversation you already have on desktop, plus a native pocket console for contexts and the approval ledger. It is not a port of the Bevy 3D app or the terminal client.

**The piano test:** Put the phone on the piano. Say half a thought to Astra, pause to play a chord, finish the thought, edit a word if needed, explicitly send, and hear a short answer. Stop playback halfway through without killing Astra's turn. Pick up the same conversation at the computer.

Core invariants that govern every layer:

1. **Three visible answers at all times** (expressed with words and shape, not color alone; TalkBack, large type, either hand, lying flat on a piano—no required long press, precise swipes, or tiny cancel targets):
   - **Who can hear me?** Active destination context and connected device identity.
   - **Is the mic open?** Mic defaults to closed and speaker defaults to off; never open on launch, reconnect, or resume.
   - **Did it land?** Explicit draft/delivery state: `Listening → Transcribing → Draft → Sending → Sent` (or `OutcomeUnknown`). `Sent` means acknowledged by the kernel, never merely accepted by STT.
2. **Silence never sends.** Tap to start, tap to finish (optional hold-to-talk). Silence may settle a recognition segment, never submit. Finishing closes the mic and leaves an editable local draft. Late recognizer finals must never overwrite manual edits.
3. **Unsent speech stays on the phone.** Partial STT and unsent mobile drafts stay local to Android (never mirrored into the shared kernel compose draft, so the phone never clobbers a desktop draft in progress). No recording archive, no crash-log transcripts, no cloud fallback, and no real audio sent to Nagaya or server generations until explicit retention/erasure exists. Only deliberately sent text leaves the device.
4. **Reconcile before retry; never retarget silently.** If connectivity drops mid-send, surface `OutcomeUnknown` and reconcile against the kernel block log by client identity before offering retry—no silent resends or duplicate utterances. If the destination context rotates or disappears while a draft is unfinished, preserve the draft, resolve the successor, and show the new destination before retry.
5. **Playback is separate from interrupting the model.** Read aloud only fresh public assistant replies (`BlockKind::Text`, `Role::Model`)—never tool chatter, thinking, drift, or history on reconnect. Stop speaker playback immediately on tap or before opening the mic; pause on audio route loss (`ACTION_AUDIO_BECOMING_NOISY`) rather than spilling onto the speaker. **Stop speaking** and **Interrupt model turn** are distinct controls.
6. **Intentional, content-free notifications and in-app approvals.** No automatic notifications on every turn or ask. Characters page the person deliberately via `DriftKind::Notification` → standalone `kaijutsu-notify` daemon → `ntfy` → UnifiedPush. Notifications are content-free by default (category + opaque reference, fixed destination outside agent control, coalesced/deduped, quiet hours + disable switch). Approvals happen authenticated in-app; conversation is not a ledger approval.

Explicitly out of v1: 3D Time Well / Heroic view, ABC music engraving and MIDI I/O, `modalkit` vi editing, inline diff viewer, `/r` local file sharing, wake words, background listening, and raw audio upload.

## Repository layout

```text
crates/
  kaijutsu-android-core/   # JNI + Rust core over kaijutsu-client + kaijutsu-present
  kaijutsu-notify/         # Standalone RPC subscriber daemon → ntfy / UnifiedPush
android/                   # Isolated Gradle + Kotlin + Jetpack Compose project (AGP 9, API 31–36)
  app/
  scripts/build-rust-arm64.sh
  build.gradle.kts
  settings.gradle.kts
```

`kaijutsu-android-core` is a normal Rust workspace crate so its state machine, draft/reconciliation logic, presentation projections, and ephemeral-kernel integration tests run via `cargo test -p kaijutsu-android-core` on Linux without an Android SDK or emulator. `android/` stays self-contained at the top level and links `libkaijutsu_android_core.so` (`arm64-v8a`) via `jniLibs`.

## Architecture

```text
┌────────────────────────────────────────────────────────────────┐
│ Android App (Kotlin + Jetpack Compose + Material 3)            │
│  - NavigationBar: Chat (Astra) · Contexts · Ledger             │
│  - Sheets: Context switcher, Tool detail, Quick `kj`, Boards   │
│  - On-device STT: ML Kit GenAI Speech Recognition (primary)    │
│    or verified createOnDeviceSpeechRecognizer (no cloud)       │
│  - Opt-in Android TextToSpeech + AudioFocus + route-loss pause │
│  - Android Keystore (StrongBox/Titan M2 Ed25519 key storage)   │
│  - UnifiedPush receiver (via ntfy distributor)                 │
│  - ProcessLifecycle + ConnectivityManager → suspend / resume   │
└───────────────────────────────┬────────────────────────────────┘
                                │ UniFFI (small mobile facade)
┌───────────────────────────────▼────────────────────────────────┐
│ kaijutsu-android-core (Rust, cdylib + rlib)                    │
│  - Owns tokio runtime + ActorHandle + ContextMirror + Ledger   │
│  - Local draft delivery state + reconcile-by-identity          │
│  - Rotation detection (explicit successor confirmation)        │
│  - Projects blocks via kaijutsu-present (AutoFold, tones, md)  │
│  - Ed25519 keypair generation + UnifiedPush payload parser     │
└──────────────┬────────────────────────────────┬────────────────┘
               │                                │
     kaijutsu-client                     kaijutsu-present
  (russh + capnp-rpc + FSM)         (format, fold, markdown, asks)
```

Android owns lifecycle, audio focus, permissions, controls, accessibility, and device storage. Rust owns connection, reconciliation, typed submission, and event identity—no second transcript store pretending to be the kernel.

### Shared crate preparation

- **`kaijutsu-client::ssh`**: Replace `insecure: bool` and hardcoded `~/.ssh/known_hosts` with `HostKeyPolicy` on `SshConfig` (`DefaultKnownHosts`, `KnownHostsFile(PathBuf)`, `PinnedFingerprint(String)`, `AcceptAny`). Android stores TOFU keys in app-private storage (or pins a verified fingerprint) and passes an explicit SSH username.
- **`kaijutsu-client::actor`**: Add `ActorHandle::suspend()`, `ActorHandle::resume()`, and `ActorHandle::reconnect_now()`, plus `ConnectionStatus::Suspended` and `NotReadyReason::Suspended`.
  - Backgrounding calls `suspend()`: closes SSH cleanly and parks without retrying during Doze.
  - Foregrounding or a `ConnectivityManager` network handoff (Wi-Fi ↔ 5G, Tailscale reconnect) calls `resume()` / `reconnect_now()` to dial immediately without waiting out exponential backoff.
- **`kaijutsu-present`**: Gate `kaish-kernel` syntax checking behind a default-on `kaish` Cargo feature (`default = ["kaish"]`), so `kaijutsu-android-core` compiles `kaijutsu-present` with `default-features = false`. Lift shared pure ask authorization (`Offer`) into `kaijutsu_present::asks` so `kaijutsu-tui` and Android share one definition.

## Authentication and pairing

Tailnet reachability is not an application credential. Every phone gets its own revocable device key:

1. On first launch, `kaijutsu-android-core` generates an Ed25519 keypair.
2. Kotlin encrypts the private key at rest with an Android Keystore key (StrongBox / Titan M2 on Pixel 11 Pro) in app-private storage.
3. The pairing screen displays the OpenSSH public key (copy / QR) and the single server command to enroll it:
   `kaijutsu-server add-key '<pubkey-file>' --as '<character>'`; a root character also needs `--role` (see `docs/operating.md`, "Host key administration")
4. The person enters one tailnet host and port (`2222`). First connect verifies the server host key fingerprint via TOFU into app-private `known_hosts` and displays which device identity is connected.

## Speech recognition and playback

### Input (on-device only)

1. **Primary recognizer:** ML Kit GenAI Speech Recognition (`com.google.mlkit:genai-speech-recognition:1.0.0-beta1`), starting with `AudioSource.fromMic()` streaming + word timings (final word offsets anchored to monotonic capture time). Verify actual locale/model availability and download status; test in airplane mode after setup; no implicit cloud fallback.
2. **Fallback recognizer:** Android `SpeechRecognizer.createOnDeviceSpeechRecognizer` *only* when on-device recognition is verified supported—never `EXTRA_PREFER_OFFLINE`.
3. **Draft isolation:** Partial results render in place without scrolling the conversation. Editing text locks edited ranges against late final updates. On permission loss, backgrounding, or phone call, capture stops cleanly and preserves the partial draft visibly. Typing stays available at all times.
4. **Testing:** Abstract the recognizer behind a Kotlin interface and test revisions, mid-thought pauses, manual edits, cancellations, and errors against a fake recognizer first.

### Output (opt-in, interruptible)

- Speaker defaults to **off**.
- Speaks only fresh public assistant replies (`BlockKind::Text`, `Role::Model`) emitted after attach—never old history on reconnect, tool calls/results, thinking, or hidden blocks.
- Opening the mic stops speaker playback first (no reliance on echo cancellation).
- Tapping stop clears current and queued speech immediately without interrupting the remote model turn.
- Register for `ACTION_AUDIO_BECOMING_NOISY` so disconnecting headphones pauses speech instead of playing out loud.
- **Pocket Cue Monitor & CAS Clip Player:** Passive opt-in listener (`Audio: off / on / live` in the top bar; defaults to **off**, no `attachAudioNode` identity required). Subscribes to kernel `RenderCue` events (`audio/*`, `CLIP_MIME`, `PREPARE_MIME`, `RENDER_FLUSH_MIME`) on the existing SSH session, resolves CAS blobs lazily over SFTP into app-private `cacheDir/cas`, enforces `REF_STALE_MAX` staleness/flush rules, decodes WAV/OGG to 48 kHz stereo PCM in Rust (`symphonia`), and plays through a lazy Android `AudioTrack` (`AudioMonitorPlayer`) that acquires `AudioFocus` only while audio is active and silences immediately on `ACTION_AUDIO_BECOMING_NOISY`, mic open, backgrounding, or tapping **Quiet**. Chat blocks referencing rendered or played CAS audio (`kj audio render`, `kj play --cas`, or `Clip` JSON) also surface tap-to-play chips that work even when the live monitor is off.
- **Inline Images, SVG & ABC Sheet Music:** Transcript cards render `ContentType::Media` CAS raster images (reusing the lazy SFTP `CasResolver` + app-private `cacheDir/cas`), `ContentType::Svg` / inline `<svg>` blocks, and `ContentType::Abc` / ```` ```abc ```` scores (engraved via `kaijutsu-abc` and rasterized to PNG via `resvg` + `tiny-skia` in `kaijutsu-android-core`) with an in-memory LRU bitmap cache and tap-to-zoom fullscreen viewer.
- **Music Stand Mode & Agent Watch (`StandScreen.kt`):** Tablet-first full-canvas Stand tab (`FLAG_KEEP_SCREEN_ON`) with a logo-free, high-powered bottom control deck (absorbing stand ledge overlap and pushing warm-paper sheet music to eye level). Renders per-system engraved ABC staves (`measure_abc_systems` / `render_abc_system_png`) with `A−/A+` vector reflow scaling, multi-voice **Part selector** (`Full Score | V:1 | V:2`, persisted per stand in `StandReadingState` so two stands can read independent trombone parts from one unified ABC score with shared bar numbers and `BeatSync`), whole-system 1-tap and Bluetooth HID pedal page turns (`PageUp`/`PageDown`/arrows), Follow vs Pin non-yanking new-chart banners, default-open tablet landscape live jam feed, two-way A/V latency sync (`AudioTrack.getTimestamp()` + route detection + per-route manual nudge driving both scheduled cue back-dating and the 60 fps `BeatSync` pulse), a content-free `MobileStandTelemetry` sheet, and a secondary `Watch` sub-mode for monitoring active agent turns and one-tap ledger approvals.
- **USB MIDI Rolling Note History (`UsbMidiInputManager.kt` + `MidiRollingBuffer.kt` + `MidiClipStrip.kt`):** Class-compliant USB MIDI input via Android `MidiManager` (MIDI 1.0 byte stream + API 33+ UMP) for living-room keyboards such as the Roland RD-2000 in `GENERIC` mode (leaving the tablet's built-in mic completely free for `Listen` and `Record Clip`). Keeps a strictly RAM-only 120 s rolling ring buffer of Note On/Off, velocity, CC 64 sustain pedal (preserving sustain state across slice boundaries and closing held notes cleanly), and pitch bend. Zero disk or network traffic until explicit **Capture** (`15s / 30s / 60s`), inline piano-roll + sustain-ribbon preview, and **Discard**, **Save** (`.mid` SMF Format 0 → SFTP → `kj cas put` → `authorBlock(Role::Asset, ContentType::Media)`, no turn), or **Send** (attaches `.mid` + readable note/sustain summary and optional draft note to trigger a turn).
- **Offline Cache & Reading-Position Stability (`LocalStateStore.kt`):** App-private atomic cache for recent context transcripts (`cacheDir/state/transcripts/`), contexts, per-context Chat reading anchors (by stable `blockId` + offset + `atBottom`), and per-context Stand chart/page/mode state (`pinnedChartKey`, `currentPage`, `pageTurnMode`, `last_tab`). Entering Chat or reopening the app snaps instantaneously to the saved position without animated traversal through history, never yanks readers scrolled up when new messages arrive (surfacing a floating `↓ New` jump pill instead), and keeps sheet music, page turns, `A−/A+` reflow, and already-cached CAS media (checked locally in `cacheDir/cas` before dialing SFTP) rock-solid through airplane mode and network blips.
- **Explicit Record Clip (`AudioClipRecorder.kt` + `AudioClipStrip.kt`):** Separate **Rec** control (distinct from on-device `Listen` STT) available in both Chat and Stand Mode for arm's-length humming, tapping, or voice notes (`16 kHz` mono 16-bit PCM WAV, capped at 60 s, captured via `AudioSource.CAMCORDER` with `MIC` fallback to avoid speech-call noise gating). Opening the mic stops speaker playback, live audio monitor, and STT first; backgrounding stops recording cleanly and preserves the local take. Shows a live dB level timeline while recording and an inline log-frequency STFT spectral timeline + moving `AudioTrack` playhead + peak dBFS health indicator (`No signal` / `Quiet` / `Peak -XX dB`) + destination context & provider label while staged, with default-on post-capture **Auto-level** (30 Hz DC-block + non-clipping peak normalization to `-3 dBFS`, capped at `+28 dB`, silence-gated below `-58 dBFS`, 1-tap toggle to **Raw** so preview and upload match WYSIWYG) and low media-volume hints. Keeps recording, saving, and model sharing distinct: unsent takes live strictly in RAM until **Discard**, **Save** (stages WAV over SFTP, ingests into kernel CAS via the operator root console, deletes `/tmp`, and authors a `(Role::Asset, BlockKind::Text, ContentType::Media)` block without starting a turn), or **Send** (attaches and submits the optional draft note to trigger a turn).

## Notifications: intentional drift + `kaijutsu-notify` + UnifiedPush

1. **Intentional drift (`kj drift notify`)**: Authorized characters (primarily Astra, governed by `gate.toml`) write a durable `BlockKind::Drift` (`DriftKind::Notification`) into the target context. A notification into a console is held for its person like other correspondence: it becomes a ledger ask and is neither visible in the prompt nor delivered to the console before an allow. Allowing it delivers the correspondence; it is not authorization to page.
2. **Standalone daemon (`kaijutsu-notify`)**: Lightweight SSH/RPC client subscribing to `ServerEvent::BlockInserted` (`DriftKind::Notification`) and `ActorHandle::ledger()` open asks. It drops held (`Pending`) or excluded notification blocks before dedupe or publishing, so a sender cannot page the phone for console-held correspondence and an allow/deny decision never triggers a page. Publishes content-free payloads by default to the configured `ntfy` server when a character sends an eligible (non-held, non-excluded) notification drift, when a ledger ask arrives assigned to the person (`ask.answerable_by(me)`), or when any open ask sits unanswered for >= 2 minutes (`--stale-ask-secs 120`, disable with `0`). Enforces fixed destination outside agent control, coalescing/deduplication, quiet hours, and a kill switch.
3. **UnifiedPush & In-App Ledger Alerts on Android**: The standard `ntfy` Android app acts as the UnifiedPush distributor (handling self-hosted Tailscale auth, Doze, and battery) for waking the phone when asleep. While Kaijutsu Android is running, `LedgerAlertNotifier` also watches live open asks and posts content-free heads-up notifications (`kaijutsu_ledger_v1`) when an ask arrives for you or sits >= 2 minutes—auto-cancelling the notification once the ask closes anywhere. Tapping any notification deep-links to `kaijutsu://context/<id>` or `kaijutsu://ask/<request_id>`; approvals and held-ledger asks remain authenticated inside the app.

### UnifiedPush JSON payload (v1 contract — content-free by default)

```json
{
  "v": 1,
  "kind": "drift_notify",
  "category": "attention",
  "context_id": "<uuid>",
  "context_label": "astra",
  "sender": "astra",
  "ref_id": "<block-key-or-ask-id>",
  "title": "Astra",
  "summary": null,
  "priority": "default"
}
```

`summary` is `null` by default (content-free); raw conversation text and tool output are never relayed automatically.

## Native Android UX

Three Material 3 `NavigationBar` destinations (leaning into Android controls—no vi modal bar or tmux seats):

1. **Chat (Home)**
   - Opens to the pinned primary context (Astra) or last-viewed context.
   - Top bar shows destination context, performer/model route, connection status, device identity indicator, and context fill %. Tapping opens a `ModalBottomSheet` context switcher.
   - Transcript projects blocks via `kaijutsu-present`: `Thinking`, `Trace`, and long `ToolCall`/`ToolResult` blocks auto-fold via `AutoFold` into tappable chips opening a scrollable monospace bottom sheet.
   - Bottom compose area anchored for one-hand / flat-on-piano reach: local draft box, explicit **Listen / Finish**, **Discard**, **Send** (and optional combined stop-and-send), **Speaker: off/on** toggle, and a separate **Interrupt turn** action when a turn is in flight.
2. **Contexts**
   - Segmented filter: **Active** | **Tree** | **Archived**.
   - **Active** uses `kaijutsu-client::rank` with running/error/ask/unread indicators, performer, context fill %, and latest tail line.
   - **Tree** shows the `senpai_ctx` hierarchy (`console → astra → banto / project supervisor → actor`).
   - Action sheet: pin as home, interrupt turn, open working board, or run quick `kj`.
3. **Ledger**
   - Live badge on the tab icon for asks where `summary.answerable_by(me)`.
   - Filter chips: **Needs You** | **All Pending** | **History**.
   - Cards show context, performer, origin, monospace planned statements, and guardian/Luna assessment when present.
   - Authenticated in-app actions: **Allow Once**, **Deny** (text or voice-dictated `--reason`), overflow sheet for **Remember** (exact / family / character), **Escalate**, **Take Over**, and **Jump to Context**. High-risk asks require explicit confirmation (not a gesture easily triggered by accident).

Secondary surfaces: **Quick `kj` sheet** (`ActorHandle::execute_kj()` + `get_kj_command_catalog()`), **Boards** stacked drill-down (`Recent` / Boards → Topics → Posts), and **Android Share Sheet (`ACTION_SEND`)** into the local draft.

## Milestones (vertical slices)

- **M1 — Foundation & Rust Vertical Slice**:
  - `docs/android.md`
  - Mobile-ready `kaijutsu-client` (`HostKeyPolicy`, `suspend`/`resume`/`reconnect_now`) and `kaijutsu-present` (optional `kaish` feature, shared `Offer`)
  - `kaijutsu-android-core` crate (UniFFI facade, Ed25519 keygen, typed send + mid-send reconnect reconciliation + rotation guard, block projection, ledger + context snapshots, UnifiedPush parser, ephemeral-kernel tests)
  - Isolated `android/` Gradle + Compose skeleton (3-tab Material 3 shell, pairing screen, fake-recognizer tests)
- **M2 — Connected Typed + Voice Slice on Pixel 11 Pro**:
  - Wire `arm64-v8a` `.so` + Android Keystore + real tailnet SSH to the kernel host
  - Prove typed roundtrip, mid-send disconnect reconciliation, and rotation handling on device
  - Wire ML Kit GenAI Speech Recognition (`AudioSource.fromMic()`, airplane-mode verified) + local-draft edit protection (piano test)
  - Wire opt-in Android `TextToSpeech` (fresh public replies only, stop-before-mic, route-loss pause, separate from model interrupt)
- **M3 — Intentional Notify**:
  - `kj drift notify` (notification drift gated in `gate.toml`; console-bound notifications are held as ledger asks and never paged by the daemon)
  - Standalone `kaijutsu-notify` daemon (`ntfy`, fixed destination, coalescing, quiet hours, disable switch, content-free default; drops held/excluded drift blocks)
  - UnifiedPush receiver + deep links in Kaijutsu Android
- **M4 — Polish & Future Audio**:
  - Boards drill-down, Share Sheet target, Quick `kj` polish, optional expressive audio channel (`AudioSource.fromPfd` + local features) once server retention/erasure is settled
