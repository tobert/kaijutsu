# Kaijutsu Android

Native Android client (`android/`, AGP 9, API 31–36, Kotlin + Jetpack Compose +
Material 3) backed by `crates/kaijutsu-android-core` via hand-written **JNI**
(`libkaijutsu_android_core.so`, `arm64-v8a`) and `crates/kaijutsu-notify`
(`ntfy` / UnifiedPush).

## Core invariants

1. **Three visible answers:** Active destination + device identity, mic state
   (starts closed; speaker starts off), and draft/delivery state
   (`Listening → Transcribing → Draft → Sending → Sent | OutcomeUnknown`).
2. **Silence never sends:** Tap to start/finish; late recognizer finals never
   overwrite manual edits.
3. **Unsent speech stays on the phone:** Partial STT and unsent drafts stay
   local (never mirrored into the kernel compose draft). Explicit **Record
   Clip** uploads WAV bytes to CAS only when the person taps **Save** or **Send**.
4. **Reconcile before retry:** On disconnect mid-send, surface `OutcomeUnknown`
   and reconcile against the kernel block log by client identity. Confirm
   successor destination after rotation.
5. **Playback ≠ interrupt:** TTS reads only fresh public assistant replies
   (`BlockKind::Text`, `Role::Model`), stops before mic open or on
   `ACTION_AUDIO_BECOMING_NOISY`, and never interrupts the model turn.
6. **Intentional, content-free notifications:** `kj drift notify`
   (`DriftKind::Notification`; held in consoles as asks) → `kaijutsu-notify`
   (`--stale-ask-secs 120`, drops held/excluded blocks) → `ntfy` / UnifiedPush.
   Approvals happen authenticated inside the app.

## Architecture & pairing

- **`crates/kaijutsu-android-core`:** Rust workspace crate (`rlib` + `cdylib`,
  `jni` feature, `kaijutsu-present` with `default-features = false`) exposing
  SSH/RPC session (`HostKeyPolicy`, `suspend`/`resume`/`reconnect_now`),
  `LocalDraft` re-export, block/ABC projection, Ed25519 keygen, UnifiedPush
  parser, and `symphonia` WAV/OGG cue decode. Runs tests on Linux with
  `cargo test -p kaijutsu-android-core`.
- **Pairing:** First launch generates an Ed25519 keypair encrypted by Android
  Keystore (StrongBox / Titan M2). Enroll on the host with
  `kaijutsu-server add-key '<pubkey-file>' --as '<character>'` (roots need
  `--role`; see [operating.md](operating.md#host-key-administration)). Server
  host key uses TOFU in app-private `known_hosts`.

## Shipped features

- **Navigation:** `Chat` (home), `Contexts` (`Active | Tree | Archived`),
  `Ledger` (`Needs You | All Pending | History`; authenticated Allow/Deny/Remember/Escalate).
- **On-device STT & TTS:** ML Kit GenAI Speech Recognition (`AudioSource.fromMic()`,
  no cloud fallback) + opt-in Android `TextToSpeech`.
- **Pocket Cue Monitor:** Passive opt-in listener (`Audio: off / on / live`)
  decoding kernel `RenderCue` CAS blobs via SFTP into 48 kHz stereo `AudioTrack`.
- **Inline media & Music Stand Mode (`StandScreen.kt`):** CAS images, SVG, and
  reflowable engraved ABC staves (`measureAbcSystems` JNI, `Full Score | V:1 | V:2`,
  HID pedal page turns, Follow vs. Pin, A/V latency sync, `Watch` sub-mode).
- **USB MIDI Rolling History (`UsbMidiInputManager.kt`):** 120 s RAM-only ring
  buffer; explicit **Capture** (15/30/60 s) → Discard, Save (`.mid` to CAS), or Send.
- **Offline Cache (`LocalStateStore.kt`):** Atomic transcript, anchor, and
  Stand state cache with airplane-mode reading and `↓ New` jump pill.
- **Explicit Record Clip (`AudioClipRecorder.kt`):** Separate **Rec** control
  (16 kHz mono WAV, max 60 s, STFT level preview, Auto-level / Raw toggle);
  RAM-only until Discard, Save (CAS via operator root console), or Send.

## UnifiedPush JSON payload (v1)

```json
{
  "v": 1,
  "kind": "drift_notify",
  "category": "attention",
  "context_id": "<uuid>",
  "context_label": "astra",
  "sender": "astra",
  "ref_id": "<block-key-or-ask-id>",
  "ask_id": null,
  "title": "Astra",
  "summary": null,
  "priority": "default"
}
```

Open M4 items and JNI follow-ups (`LocalDraft` over JNI, persisted
`SessionInner::pending`, `FreshReplyTracker` baseline, `kaijutsu-notify`
watermarks and `--quiet-tz`, Boards drill-down, Share Sheet, Quick `kj`) are
tracked in [issues.md](issues.md).
