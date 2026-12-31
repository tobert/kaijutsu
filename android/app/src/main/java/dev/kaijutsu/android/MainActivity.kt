package dev.kaijutsu.android

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.Network
import android.os.BatteryManager
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.util.Log
import android.view.KeyEvent
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.ProcessLifecycleOwner
import androidx.lifecycle.lifecycleScope
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import dev.kaijutsu.android.core.AudioFrame
import dev.kaijutsu.android.core.AudioFrameParser
import dev.kaijutsu.android.core.ChatScrollAnchor
import dev.kaijutsu.android.core.ContextRotation
import dev.kaijutsu.android.core.DeviceIdentity
import dev.kaijutsu.android.core.DraftPhaseUi
import dev.kaijutsu.android.core.ImageAttachmentState
import dev.kaijutsu.android.core.KeypairMaterial
import dev.kaijutsu.android.core.KeystoreVault
import dev.kaijutsu.android.core.LocalStateStore
import dev.kaijutsu.android.core.MediaBitmapCache
import dev.kaijutsu.android.core.MobileAskRow
import dev.kaijutsu.android.core.MobileAudioRef
import dev.kaijutsu.android.core.MobileBeatSnapshot
import dev.kaijutsu.android.core.MobileBlock
import dev.kaijutsu.android.core.MobileConnectConfig
import dev.kaijutsu.android.core.MobileContextSummary
import dev.kaijutsu.android.core.MobileStandTelemetry
import dev.kaijutsu.android.core.MobileVisual
import dev.kaijutsu.android.core.NativeBridge
import dev.kaijutsu.android.core.PairUriParser
import dev.kaijutsu.android.core.PedalAction
import dev.kaijutsu.android.core.RotatedSuccessor
import dev.kaijutsu.android.core.SavedServer
import dev.kaijutsu.android.core.ServerProfileStore
import dev.kaijutsu.android.core.StandBrightnessMode
import dev.kaijutsu.android.core.StandDisplayCapabilities
import dev.kaijutsu.android.core.StandDisplayController
import dev.kaijutsu.android.core.StandLiveSnapshot
import dev.kaijutsu.android.core.StandReadingMode
import dev.kaijutsu.android.core.StandReadingState
import dev.kaijutsu.android.core.StandState
import dev.kaijutsu.android.core.SurfaceCommandReplyWire
import dev.kaijutsu.android.core.SurfaceOutcomeWire
import dev.kaijutsu.android.core.SurfaceStateWire
import dev.kaijutsu.android.core.TailscaleDetector
import dev.kaijutsu.android.core.TailscaleStatus
import dev.kaijutsu.android.core.TranscriptReply
import dev.kaijutsu.android.core.decodeTranscriptReply
import dev.kaijutsu.android.core.loadAndDownscaleImage
import dev.kaijutsu.android.midi.UsbMidiInputManager
import dev.kaijutsu.android.notify.KaijutsuPushReceiver
import dev.kaijutsu.android.notify.LedgerAlertNotifier
import dev.kaijutsu.android.speech.AudioClipRecorder
import dev.kaijutsu.android.speech.AudioMonitorPlayer
import dev.kaijutsu.android.speech.ClipCaptureState
import dev.kaijutsu.android.speech.MlKitGenAiSpeechEngine
import dev.kaijutsu.android.speech.OnDeviceSpeechEngine
import dev.kaijutsu.android.speech.SpeechEvent
import dev.kaijutsu.android.speech.SpeechPlayer
import dev.kaijutsu.android.speech.WavClipCodec
import dev.kaijutsu.android.ui.KaijutsuApp
import dev.kaijutsu.android.ui.KaijutsuTheme
import dev.kaijutsu.android.ui.RootTab
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.unifiedpush.android.connector.UnifiedPush
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Main Activity hosting Kaijutsu Android's Compose UI, lifecycle suspend/resume,
 * network-handoff `reconnectNow`, on-device speech capture, and opt-in TTS.
 */
class MainActivity : ComponentActivity() {
    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
    }

    private lateinit var vault: KeystoreVault
    private lateinit var profileStore: ServerProfileStore
    private lateinit var localStateStore: LocalStateStore
    private lateinit var ledgerAlertNotifier: LedgerAlertNotifier
    private lateinit var speechPlayer: SpeechPlayer
    private lateinit var audioMonitorPlayer: AudioMonitorPlayer
    private lateinit var usbMidiManager: UsbMidiInputManager
    private val audioClipRecorder = AudioClipRecorder()
    private val mediaBitmapCache = MediaBitmapCache()
    private var speechEngine: OnDeviceSpeechEngine? = null
    private var pendingMicAction: String? = null
    private var listenJob: Job? = null
    private var pollJob: Job? = null
    private var audioPollJob: Job? = null
    private var surfacePollJob: Job? = null
    private var surfaceCueJob: Job? = null
    private var remoteRecordTimeoutJob: Job? = null

    private val sessionHandle = AtomicLong(0L)
    private val sessionMutex = Mutex()
    // Serialize display application, including folds, across the JNI and disk suspensions.
    private val transcriptMutex = Mutex()
    private var transcriptGeneration = 0L
    private var appliedTranscriptToken: String? = null
    private var lastCachedTranscript: List<MobileBlock>? = null
    private var resetTranscriptOnWake = false
    private val isForegrounded = AtomicBoolean(true)

    private var editRevision: Long = 0L
    private var activeCaptureId: Long = 0L
    private var activeCaptureEditRevision: Long = -1L

    /** Per-context unsent drafts so context switches and deep links never silently retarget a draft. */
    private val draftsByContext = mutableMapOf<String, String>()
    private val dictatedByContext = mutableMapOf<String, Boolean>()
    private var draftWasDictated = false
    private var pendingDeepLinkContextId: String? = null
    private val dismissedRotationContexts = mutableSetOf<String>()
    private var activeContextLiveLabel: String? = null
    private var activeContextPerformer: String? = null

    private var selectedTab by mutableStateOf(RootTab.Chat)
    private var showPairingSheet by mutableStateOf(false)
    private var tailscaleStatus by mutableStateOf(TailscaleStatus(false, null))
    private var savedServers by mutableStateOf<List<SavedServer>>(emptyList())
    private var prefillServer by mutableStateOf<SavedServer?>(null)
    private var prefillVersion by mutableLongStateOf(0L)
    private var activeContextId by mutableStateOf<String?>(null)
    private var activeContextLabel by mutableStateOf("")
    private var detectedRotation by mutableStateOf<RotatedSuccessor?>(null)
    private var connectionSummary by mutableStateOf("Offline")
    private var isConnectedLive by mutableStateOf(false)
    private var blocks by mutableStateOf<List<MobileBlock>>(emptyList())
    private var activeChatAnchor by mutableStateOf<ChatScrollAnchor?>(null)
    private var activeStandState by mutableStateOf(StandReadingState())
    private var contexts by mutableStateOf<List<MobileContextSummary>>(emptyList())
    private var asks by mutableStateOf<List<MobileAskRow>>(emptyList())
    private var draftText by mutableStateOf("")
    private var partialText by mutableStateOf("")
    private var draftPhase by mutableStateOf<DraftPhaseUi>(DraftPhaseUi.Idle)
    private var speakerEnabled by mutableStateOf(false)
    private var audioMonitorEnabled by mutableStateOf(false)
    private var loadingAudioHash by mutableStateOf<String?>(null)
    private var clipMediaVolumeWarning by mutableStateOf<String?>(null)
    private var imageState by mutableStateOf(ImageAttachmentState())
    private var beatSnapshot by mutableStateOf(MobileBeatSnapshot())
    private var beatAnchoredMonoMs by mutableLongStateOf(0L)
    private var standTelemetry by mutableStateOf<MobileStandTelemetry?>(null)
    private var standPinnedChartKey by mutableStateOf<String?>(null)
    private var staffScalePct by mutableIntStateOf(105)
    private var standReadingMode by mutableStateOf(StandReadingMode.Color)
    private var standBrightnessMode by mutableStateOf(StandBrightnessMode.Auto)
    private var standDisplayCapabilities by mutableStateOf(StandDisplayCapabilities())
    private var remoteMicArmed by mutableStateOf(false)
    private var surfaceCueText by mutableStateOf<String?>(null)
    private var remotePageSignal by mutableStateOf<Pair<Long, String>?>(null)
    private var remoteVoiceSignal by mutableStateOf<Pair<Long, String?>?>(null)
    private var remotePinSignal by mutableStateOf<Pair<Long, Boolean>?>(null)
    private var remoteChartSignal by mutableStateOf<Pair<Long, String?>?>(null)
    private var remoteSignalSeq = 0L
    private var standLiveSnapshot = StandLiveSnapshot()
    private var manualNudgeMs by mutableLongStateOf(0L)
    private var pedalNextSignal by mutableLongStateOf(0L)
    private var pedalPrevSignal by mutableLongStateOf(0L)
    private var standDraftInputActive = false
    private var deviceDisplayNameCached = "Android"
    private var displayHzCached = 60
    private var publicKeyOpenssh by mutableStateOf<String?>(null)
    private var fingerprint by mutableStateOf<String?>(null)
    private var nextCaptureId by mutableLongStateOf(1L)

    private val pickImageLauncher =
        registerForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
            if (uri == null) return@registerForActivityResult
            lifecycleScope.launch {
                val res = withContext(Dispatchers.IO) {
                    loadAndDownscaleImage(applicationContext, uri)
                }
                res.onSuccess { staged ->
                    imageState = ImageAttachmentState(staged = staged)
                }.onFailure { err ->
                    Log.e("KaijutsuImage", "Image load failed for uri=$uri", err)
                    Toast.makeText(
                        this@MainActivity,
                        "Image load failed: ${err.message ?: err.javaClass.simpleName}",
                        Toast.LENGTH_LONG,
                    ).show()
                }
            }
        }

    private val requestMicPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            val action = pendingMicAction
            pendingMicAction = null
            if (!granted) return@registerForActivityResult
            when (action) {
                "clip" -> startClipRecordingInternal()
                else -> startListeningInternal()
            }
        }

    private val requestNotificationPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { /* no-op */ }

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            runOnUiThread {
                tailscaleStatus = TailscaleDetector.detect(this@MainActivity)
                if (isForegrounded.get()) invalidateTranscriptDisplay()
            }
            if (!isForegrounded.get() || !NativeBridge.isLoaded) return
            lifecycleScope.launch(Dispatchers.IO) {
                sessionMutex.withLock {
                    if (!isForegrounded.get()) return@withLock
                    val handle = sessionHandle.get()
                    if (handle != 0L) {
                        NativeBridge.reconnectNow(handle)
                    }
                }
            }
        }

        override fun onLost(network: Network) {
            runOnUiThread { tailscaleStatus = TailscaleDetector.detect(this@MainActivity) }
        }
    }

    private val appLifecycleObserver = object : DefaultLifecycleObserver {
        override fun onStop(owner: LifecycleOwner) {
            isForegrounded.set(false)
            invalidateTranscriptDisplay()
            remoteMicArmed = false
            remoteRecordTimeoutJob?.cancel()
            pushSurfaceState()
            // Invariant: mic always closes on backgrounding, preserving any partial draft or staged clip visibly.
            closeMicPreservingDraft()
            audioClipRecorder.stop()
            speechPlayer.stopImmediately()
            audioMonitorPlayer.stopImmediately()
            if (::localStateStore.isInitialized) {
                localStateStore.flushPositions()
            }
            if (NativeBridge.isLoaded) {
                lifecycleScope.launch(Dispatchers.IO) {
                    sessionMutex.withLock {
                        val handle = sessionHandle.get()
                        if (handle != 0L) {
                            NativeBridge.suspend(handle)
                        }
                    }
                }
            }
        }

        override fun onStart(owner: LifecycleOwner) {
            isForegrounded.set(true)
            invalidateTranscriptDisplay()
            resetTranscriptOnWake = true
            // Invariant: mic NEVER opens on resume.
            if (NativeBridge.isLoaded) {
                lifecycleScope.launch(Dispatchers.IO) {
                    sessionMutex.withLock {
                        val handle = sessionHandle.get()
                        if (handle != 0L) {
                            NativeBridge.resume(handle)
                        }
                    }
                }
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()

        vault = KeystoreVault(this)
        publicKeyOpenssh = vault.publicKeyOpenssh()
        fingerprint = vault.fingerprint()

        speechPlayer = SpeechPlayer(this).apply { init() }
        audioMonitorPlayer = AudioMonitorPlayer(this).apply { init() }
        usbMidiManager = UsbMidiInputManager(this).apply { start() }
        ledgerAlertNotifier = LedgerAlertNotifier(this)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            speechEngine = MlKitGenAiSpeechEngine(this)
        }

        ProcessLifecycleOwner.get().lifecycle.addObserver(appLifecycleObserver)
        val cm = getSystemService(CONNECTIVITY_SERVICE) as ConnectivityManager
        runCatching { cm.registerDefaultNetworkCallback(networkCallback) }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestNotificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        }

        // Register with UnifiedPush (ntfy distributor) if installed.
        runCatching {
            UnifiedPush.tryUseCurrentOrDefaultDistributor(this) { ok ->
                if (ok) {
                    UnifiedPush.register(this)
                }
            }
        }

        val prefs = getSharedPreferences("kaijutsu_conn", MODE_PRIVATE)
        val pushPrefs = getSharedPreferences(KaijutsuPushReceiver.PREFS_NAME, MODE_PRIVATE)
        profileStore = ServerProfileStore(prefs)
        localStateStore = LocalStateStore(cacheDir.resolve("state"), prefs)
        savedServers = profileStore.loadAll()
        tailscaleStatus = TailscaleDetector.detect(this)

        // Hydrate cached contexts, last viewed transcript, reading anchor, and
        // Stand chart/page immediately so cold launch and airplane mode show
        // stable music & conversation before SSH connects.
        val cachedContexts = localStateStore.loadContexts()
        if (cachedContexts.isNotEmpty()) {
            contexts = cachedContexts
        }
        val savedTab = prefs.getString("last_tab", null)
        if (savedTab == "stand") {
            selectedTab = RootTab.Stand
        }
        val savedLastCtxId = prefs.getString("last_context_id", null)
        val savedLastCtxLabel = prefs.getString("last_context_label", null)
        if (!savedLastCtxId.isNullOrBlank()) {
            activeContextId = savedLastCtxId
            activeContextLabel = savedLastCtxLabel
                ?: cachedContexts.firstOrNull { it.contextId == savedLastCtxId }?.label
                ?: savedLastCtxId.take(8)
            activeContextLiveLabel = activeContextLabel
            activeContextPerformer = cachedContexts.firstOrNull { it.contextId == savedLastCtxId }?.performer
            activeChatAnchor = localStateStore.getChatAnchor(savedLastCtxId)
            activeStandState = localStateStore.getStandState(savedLastCtxId)
            localStateStore.loadTranscript(savedLastCtxId)?.let { cachedBlocks ->
                blocks = cachedBlocks
            }
        }

        // Restore unsent typed drafts across configuration changes (e.g. rotation).
        // Partial STT and audio clips are never placed in savedInstanceState.
        if (savedInstanceState != null) {
            savedInstanceState.getBundle(STATE_DRAFTS_BUNDLE)?.let { bundle ->
                for (key in bundle.keySet()) {
                    bundle.getString(key)?.takeIf { it.isNotBlank() }?.let { text ->
                        draftsByContext[key] = text
                    }
                }
            }
            val savedDraftCtx = savedInstanceState.getString(STATE_DRAFT_CTX_ID)
            val savedDraft = savedInstanceState.getString(STATE_DRAFT_TEXT).orEmpty()
            if (savedDraft.isNotBlank() && (savedDraftCtx == null || savedDraftCtx == activeContextId)) {
                draftText = savedDraft
                draftPhase = DraftPhaseUi.Draft
                activeContextId?.let { draftsByContext[it] = savedDraft }
            }
        }

        handleIncomingIntent(intent)

        // Auto-connect if device key and server host are already saved;
        // otherwise open the setup sheet directly so an empty startup never
        // lands on a blank transcript.
        val savedHost = prefs.getString("host", "") ?: ""
        val savedPort = prefs.getInt("port", 2222)
        val savedUser = prefs.getString("username", "console") ?: "console"
        val savedPinnedFp = prefs.getString("pinned_fingerprint", null)
        val needsInitialSetup = savedHost.isBlank() || !vault.hasKeypair()
        val deviceName = DeviceIdentity.displayName(this)
        deviceDisplayNameCached = deviceName
        displayHzCached = runCatching { display?.refreshRate?.toInt()?.coerceIn(30, 240) ?: 60 }.getOrDefault(60)
        staffScalePct = prefs.getInt("stand_staff_scale_pct", 105).coerceIn(75, 150)
        standDisplayCapabilities = StandDisplayController.detectCapabilities(this)
        standReadingMode = StandReadingMode.fromPref(prefs.getString("stand_reading_mode", null))
        standBrightnessMode = StandBrightnessMode.fromPref(prefs.getString("stand_brightness_mode", null))
        manualNudgeMs = loadRouteNudge(prefs, audioMonitorPlayer.hardwareMetrics.value.route)

        // Push live hardware route & AudioTrack.getTimestamp() latency into Rust core.
        lifecycleScope.launch {
            audioMonitorPlayer.hardwareMetrics.collect { metrics ->
                manualNudgeMs = loadRouteNudge(prefs, metrics.route)
                pushAudioTelemetryToRust(metrics, manualNudgeMs)
            }
        }

        if (needsInitialSetup) {
            showPairingSheet = true
        } else if (!showPairingSheet) {
            connectToServer(savedHost, savedPort, savedUser, savedPinnedFp)
        }

        setContent {
            val isSpeaking by speechPlayer.isSpeaking.collectAsState()
            val isAudioPlaying by audioMonitorPlayer.isPlaying.collectAsState()
            val playbackProgress by audioMonitorPlayer.playbackProgress.collectAsState()
            val hardwareMetrics by audioMonitorPlayer.hardwareMetrics.collectAsState()
            val clipState by audioClipRecorder.state.collectAsState()
            val midiState by usbMidiManager.state.collectAsState()
            val activeCtxInfo = contexts.firstOrNull { it.contextId == activeContextId }
            val clipDestinationLabel = buildString {
                append(activeContextLabel.ifBlank { activeCtxInfo?.label.orEmpty() })
                val route = activeCtxInfo?.modelRoute?.trim().orEmpty()
                if (route.isNotEmpty()) {
                    if (isNotEmpty()) append(" · ")
                    append(route)
                }
            }

            KaijutsuTheme {
                KaijutsuApp(
                    selectedTab = selectedTab,
                    onSelectTab = { tab ->
                        selectedTab = tab
                        if (tab != RootTab.Stand && remoteMicArmed) {
                            remoteMicArmed = false
                        }
                        if (tab == RootTab.Chat || tab == RootTab.Stand) {
                            prefs.edit().putString("last_tab", if (tab == RootTab.Stand) "stand" else "chat").apply()
                        }
                        if (tab == RootTab.Contexts) {
                            refreshContexts()
                        }
                        pushSurfaceState()
                    },
                    showPairingSheet = showPairingSheet,
                    onShowPairingSheetChange = { open ->
                        if (open) {
                            tailscaleStatus = TailscaleDetector.detect(this@MainActivity)
                        }
                        showPairingSheet = open
                    },
                    deviceDisplayName = deviceName,
                    tailscaleStatus = tailscaleStatus,
                    savedServers = savedServers,
                    prefillServer = prefillServer,
                    prefillVersion = prefillVersion,
                    contextLabel = activeContextLabel,
                    activeContextId = activeContextId,
                    connectionSummary = connectionSummary,
                    isOffline = !isConnectedLive,
                    deviceIdentity = fingerprint?.take(18),
                    turnInFlight = contexts.firstOrNull { it.contextId == activeContextId }?.running == true,
                    blocks = blocks,
                    chatScrollAnchor = activeChatAnchor,
                    onSaveChatScrollAnchor = { ctxId, anchor ->
                        localStateStore.putChatAnchor(ctxId, anchor)
                        if (activeContextId == ctxId) {
                            activeChatAnchor = anchor
                        }
                    },
                    standReadingState = activeStandState,
                    onSaveStandReadingState = { ctxId, state ->
                        localStateStore.putStandState(ctxId, state)
                        if (activeContextId == ctxId) {
                            activeStandState = state
                        }
                    },
                    contexts = contexts,
                    asks = asks,
                    draftText = draftText,
                    partialText = partialText,
                    draftPhase = draftPhase,
                    clipState = clipState,
                    clipDestinationLabel = clipDestinationLabel,
                    clipPreviewProgress = playbackProgress,
                    clipMediaVolumeWarning = clipMediaVolumeWarning,
                    midiState = midiState,
                    imageState = imageState,
                    detectedRotation = detectedRotation,
                    speakerEnabled = speakerEnabled,
                    isSpeaking = isSpeaking,
                    audioMonitorEnabled = audioMonitorEnabled,
                    isAudioPlaying = isAudioPlaying,
                    loadingAudioHash = loadingAudioHash,
                    beatSnapshot = beatSnapshot,
                    beatAnchoredMonoMs = beatAnchoredMonoMs,
                    hardwareMetrics = hardwareMetrics,
                    displayHz = displayHzCached,
                    manualNudgeMs = manualNudgeMs,
                    standTelemetry = standTelemetry,
                    standPinnedChartKey = standPinnedChartKey,
                    staffScalePct = staffScalePct,
                    standReadingMode = standReadingMode,
                    standBrightnessMode = standBrightnessMode,
                    standDisplayCapabilities = standDisplayCapabilities,
                    remoteMicArmed = remoteMicArmed,
                    onRemoteMicArmedChange = { armed ->
                        remoteMicArmed = armed
                        if (!armed) {
                            remoteRecordTimeoutJob?.cancel()
                        }
                        pushSurfaceState()
                    },
                    surfaceCueText = surfaceCueText,
                    onDismissSurfaceCue = {
                        surfaceCueJob?.cancel()
                        surfaceCueText = null
                    },
                    remotePageSignal = remotePageSignal,
                    remoteVoiceSignal = remoteVoiceSignal,
                    remotePinSignal = remotePinSignal,
                    remoteChartSignal = remoteChartSignal,
                    onStandLiveSnapshot = { snap ->
                        standLiveSnapshot = snap
                        pushSurfaceState()
                    },
                    pedalNextSignal = pedalNextSignal,
                    pedalPrevSignal = pedalPrevSignal,
                    publicKeyOpenssh = publicKeyOpenssh,
                    fingerprint = fingerprint,
                    unifiedPushEndpoint = pushPrefs.getString(KaijutsuPushReceiver.KEY_ENDPOINT, null),
                    initialHost = prefs.getString("host", "") ?: "",
                    initialPort = (prefs.getInt("port", 2222)).toString(),
                    initialUsername = prefs.getString("username", "console") ?: "console",
                    initialPinnedFingerprint = savedPinnedFp,
                    onToggleBlockFold = ::toggleBlockFold,
                    onDraftTextChange = { updated ->
                        // Close active mic cleanly on manual edit so mic indicator never lies
                        // and late recognizer callbacks cannot overwrite the edit.
                        if (listenJob != null) {
                            listenJob?.cancel()
                            listenJob = null
                        }
                        editRevision += 1
                        draftText = updated
                        partialText = ""
                        activeContextId?.let { saveContextDraft(it, updated) }
                        if (draftPhase !is DraftPhaseUi.Sending &&
                            draftPhase !is DraftPhaseUi.OutcomeUnknown &&
                            draftPhase !is DraftPhaseUi.DestinationRotated
                        ) {
                            draftPhase = if (updated.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
                        }
                    },
                    onStartListening = ::onRequestStartListening,
                    onFinishListening = ::closeMicPreservingDraft,
                    onStartClipRecording = ::onRequestStartClipRecording,
                    onStopClipRecording = { audioClipRecorder.stop() },
                    onToggleClipPreview = ::toggleStagedClipPreview,
                    onToggleClipAutoLevel = {
                        audioMonitorPlayer.stopImmediately()
                        audioClipRecorder.toggleAutoLevel()
                    },
                    onDiscardClip = {
                        audioMonitorPlayer.stopImmediately()
                        clipMediaVolumeWarning = null
                        audioClipRecorder.discard()
                    },
                    onSaveClipOnly = { uploadStagedAudioClip(triggerTurn = false) },
                    onSendClip = { uploadStagedAudioClip(triggerTurn = true) },
                    onCaptureMidiWindow = { windowSec ->
                        if (usbMidiManager.captureLastSeconds(windowSec) == null) {
                            Toast.makeText(this@MainActivity, "No MIDI notes in the last ${windowSec}s", Toast.LENGTH_SHORT).show()
                        }
                    },
                    onDiscardMidiClip = { usbMidiManager.discardStagedClip() },
                    onSaveMidiClipOnly = { uploadStagedMidiClip(triggerTurn = false) },
                    onSendMidiClip = { uploadStagedMidiClip(triggerTurn = true) },
                    onPickImage = {
                        pickImageLauncher.launch(
                            PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly),
                        )
                    },
                    onDiscardImage = { imageState = ImageAttachmentState() },
                    onSaveImageOnly = { uploadStagedImage(triggerTurn = false) },
                    onSendImage = { uploadStagedImage(triggerTurn = true) },
                    onDiscardDraft = {
                        listenJob?.cancel()
                        listenJob = null
                        editRevision += 1
                        draftText = ""
                        partialText = ""
                        draftWasDictated = false
                        activeContextId?.let {
                            draftsByContext.remove(it)
                            dictatedByContext.remove(it)
                        }
                        draftPhase = DraftPhaseUi.Idle
                    },
                    onSendDraft = ::sendCurrentDraft,
                    onReconcilePending = ::reconcilePending,
                    onConfirmRotatedSuccessor = {
                        val rotated = draftPhase as? DraftPhaseUi.DestinationRotated ?: return@KaijutsuApp
                        followRotatedSuccessor(
                            successorId = rotated.successorId,
                            successorLabel = rotated.successorLabel,
                            moveDraft = true,
                        )
                    },
                    onFollowRotatedSuccessor = {
                        val rotated = detectedRotation ?: return@KaijutsuApp
                        followRotatedSuccessor(
                            successorId = rotated.successorId,
                            successorLabel = rotated.successorLabel,
                            moveDraft = draftText.isNotBlank() || partialText.isNotBlank(),
                        )
                    },
                    onDismissRotatedNotice = {
                        detectedRotation?.let { dismissedRotationContexts.add(it.oldContextId) }
                        detectedRotation = null
                    },
                    onToggleSpeaker = {
                        speakerEnabled = !speakerEnabled
                        if (!speakerEnabled) speechPlayer.stopImmediately()
                    },
                    onStopSpeaking = {
                        speechPlayer.stopImmediately()
                        audioMonitorPlayer.stopImmediately()
                    },
                    onToggleAudioMonitor = ::toggleAudioMonitor,
                    onPlayAudioClip = ::playCasAudioClip,
                    onLoadVisualBitmap = { visual, widthPx ->
                        mediaBitmapCache.loadVisual(visual, widthPx) { sessionHandle.get() }
                    },
                    onMeasureAbcSystems = { src, widthPx, scale, voice ->
                        mediaBitmapCache.measureAbcSystems(src, widthPx, scale, voice)
                    },
                    onLoadAbcSystemBitmap = { src, idx, widthPx, scale, voice ->
                        mediaBitmapCache.loadAbcSystemBitmap(src, idx, widthPx, scale, voice)
                    },
                    onOpenChartInStand = { chartKey ->
                        standPinnedChartKey = chartKey
                        selectedTab = RootTab.Stand
                    },
                    onStaffScaleChange = { nextScale ->
                        val clamped = nextScale.coerceIn(75, 150)
                        staffScalePct = clamped
                        prefs.edit().putInt("stand_staff_scale_pct", clamped).apply()
                    },
                    onStandReadingModeChange = { nextMode ->
                        standReadingMode = nextMode
                        prefs.edit().putString("stand_reading_mode", nextMode.prefValue).apply()
                        pushSurfaceState()
                    },
                    onStandBrightnessModeChange = { nextBrightness ->
                        standBrightnessMode = nextBrightness
                        prefs.edit().putString("stand_brightness_mode", nextBrightness.prefValue).apply()
                        pushSurfaceState()
                    },
                    onManualNudgeChange = { nextNudge ->
                        val clamped = nextNudge.coerceIn(-120L, 120L)
                        manualNudgeMs = clamped
                        val route = audioMonitorPlayer.hardwareMetrics.value.route
                        prefs.edit().putLong("av_nudge_$route", clamped).apply()
                        pushAudioTelemetryToRust(audioMonitorPlayer.hardwareMetrics.value, clamped)
                    },
                    onCopyTelemetry = ::copyStandTelemetryToClipboard,
                    onRefreshTelemetry = ::refreshStandTelemetry,
                    onStandDraftInputActiveChange = { active -> standDraftInputActive = active },
                    onInterruptModelTurn = {
                        val ctx = activeContextId ?: return@KaijutsuApp
                        val handle = sessionHandle.get()
                        if (handle != 0L && NativeBridge.isLoaded) {
                            lifecycleScope.launch(Dispatchers.IO) {
                                NativeBridge.interruptTurn(handle, ctx, false)
                            }
                        }
                    },
                    onSelectContext = { ctx ->
                        if (ctx.archived) {
                            dismissedRotationContexts.add(ctx.contextId)
                        }
                        switchActiveContext(ctx.contextId, ctx.label)
                        selectedTab = RootTab.Chat
                    },
                    onRefreshContexts = ::refreshContexts,
                    onAllowAskOnce = { reqId -> decideAsk(reqId, "\"allow_once\"", "") },
                    onDenyAsk = { reqId, reason -> decideAsk(reqId, "\"deny\"", reason ?: "") },
                    onJumpToContext = { ctxId ->
                        val label = contexts.firstOrNull { it.contextId == ctxId }?.label ?: ctxId.take(8)
                        switchActiveContext(ctxId, label)
                        selectedTab = RootTab.Chat
                    },
                    onRefreshAsks = { includeHistory -> refreshAsks(includeHistory) },
                    onGenerateKey = ::generateDeviceKey,
                    onScanQr = ::scanPairingQr,
                    onRemoveSavedServer = { server ->
                        savedServers = profileStore.remove(server)
                    },
                    onConnect = { server ->
                        prefs.edit()
                            .putString("host", server.host)
                            .putInt("port", server.port)
                            .putString("username", server.username)
                            .putString("pinned_fingerprint", server.pinnedFingerprint)
                            .apply()
                        savedServers = profileStore.upsert(server)
                        connectToServer(server.host, server.port, server.username, server.pinnedFingerprint)
                    },
                    onExitApp = { finish() },
                )
            }
        }
    }

    override fun onPause() {
        // Close mic immediately on activity pause (no 700ms ProcessLifecycleOwner lag).
        closeMicPreservingDraft()
        audioClipRecorder.stop()
        speechPlayer.stopImmediately()
        if (::localStateStore.isInitialized) {
            localStateStore.flushPositions()
        }
        super.onPause()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleIncomingIntent(intent)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        // Bluetooth page-turner pedals (AirTurn, PageFlip, Donner, etc.) emit
        // PageUp/PageDown or D-pad keys; route them to Stand page turns unless
        // the user is actively editing a draft.
        if (selectedTab == RootTab.Stand && !standDraftInputActive && event.action == KeyEvent.ACTION_DOWN) {
            when (StandState.mapHardwareKeyToPedal(event.keyCode)) {
                PedalAction.NextPage -> {
                    pedalNextSignal += 1L
                    return true
                }
                PedalAction.PrevPage -> {
                    pedalPrevSignal += 1L
                    return true
                }
                null -> {}
            }
        }
        return super.dispatchKeyEvent(event)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        activeContextId?.let { saveContextDraft(it, draftText) }
        val draftsBundle = Bundle()
        draftsByContext.forEach { (ctxId, text) ->
            if (text.isNotBlank()) draftsBundle.putString(ctxId, text)
        }
        outState.putBundle(STATE_DRAFTS_BUNDLE, draftsBundle)
        if (draftText.isNotBlank()) {
            outState.putString(STATE_DRAFT_CTX_ID, activeContextId)
            outState.putString(STATE_DRAFT_TEXT, draftText)
        }
    }

    override fun onDestroy() {
        isForegrounded.set(false)
        pollJob?.cancel()
        audioPollJob?.cancel()
        surfacePollJob?.cancel()
        surfaceCueJob?.cancel()
        remoteRecordTimeoutJob?.cancel()
        listenJob?.cancel()
        audioClipRecorder.shutdown()
        usbMidiManager.shutdown()
        speechEngine?.close()
        speechPlayer.shutdown()
        audioMonitorPlayer.shutdown()
        mediaBitmapCache.clear()
        ProcessLifecycleOwner.get().lifecycle.removeObserver(appLifecycleObserver)
        val cm = getSystemService(CONNECTIVITY_SERVICE) as ConnectivityManager
        runCatching { cm.unregisterNetworkCallback(networkCallback) }
        val handle = sessionHandle.getAndSet(0L)
        if (handle != 0L && NativeBridge.isLoaded) {
            // Drop Tokio runtime off the main thread to avoid ANR.
            Thread({ NativeBridge.disconnect(handle) }, "kaijutsu-disconnect").start()
        }
        super.onDestroy()
    }

    private fun saveContextDraft(contextId: String, text: String) {
        if (text.isBlank()) {
            draftsByContext.remove(contextId)
            dictatedByContext.remove(contextId)
            draftWasDictated = false
        } else {
            draftsByContext[contextId] = text
            dictatedByContext[contextId] = draftWasDictated
        }
    }

    private fun switchActiveContext(newContextId: String, newLabel: String) {
        if (activeContextId == newContextId) {
            activeContextLabel = newLabel
            refreshTranscript(newContextId, resetBaseline = true)
            return
        }
        // Close mic and stash any unsent draft under the previous context so
        // switching contexts never silently retargets a draft.
        closeMicPreservingDraft()
        audioClipRecorder.stop()
        activeContextId?.let { prev -> saveContextDraft(prev, draftText) }

        invalidateTranscriptDisplay()
        activeContextId = newContextId
        activeContextLabel = newLabel
        val targetInfo = contexts.firstOrNull { it.contextId == newContextId }
        activeContextLiveLabel = targetInfo?.takeIf { !it.archived }?.label ?: newLabel.takeIf { it.isNotBlank() }
        activeContextPerformer = targetInfo?.performer
        detectedRotation = null
        standPinnedChartKey = null
        activeChatAnchor = localStateStore.getChatAnchor(newContextId)
        activeStandState = localStateStore.getStandState(newContextId)
        blocks = localStateStore.loadTranscript(newContextId).orEmpty()
        localStateStore.flushPositions()
        getSharedPreferences("kaijutsu_conn", MODE_PRIVATE)
            .edit()
            .putString("last_context_id", newContextId)
            .putString("last_context_label", newLabel)
            .apply()

        val restored = draftsByContext[newContextId].orEmpty()
        draftWasDictated = dictatedByContext[newContextId] == true && restored.isNotBlank()
        editRevision += 1
        draftText = restored
        partialText = ""
        draftPhase = if (restored.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft

        refreshTranscript(newContextId, resetBaseline = true)
    }

    /**
     * Explicit user confirmation to jump from a rotated/archived context to its
     * live successor. When [moveDraft] is true (user clicked "Use new" / "Move draft"),
     * the unsent draft and its dictation flag carry over cleanly to the successor.
     */
    private fun followRotatedSuccessor(
        successorId: String?,
        successorLabel: String?,
        moveDraft: Boolean,
    ) {
        if (successorId == null) {
            detectedRotation = null
            if (draftPhase is DraftPhaseUi.DestinationRotated) {
                draftPhase = if (draftText.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
            }
            return
        }
        val resolvedLabel = successorLabel
            ?: contexts.firstOrNull { it.contextId == successorId }?.label
            ?: successorId.take(8)
        if (!moveDraft) {
            switchActiveContext(successorId, resolvedLabel)
            return
        }
        closeMicPreservingDraft()
        val oldCtx = activeContextId
        val carriedDraft = draftText
        val carriedDictated = draftWasDictated
        oldCtx?.let {
            draftsByContext.remove(it)
            dictatedByContext.remove(it)
        }
        invalidateTranscriptDisplay()
        activeContextId = successorId
        activeContextLabel = resolvedLabel
        val targetInfo = contexts.firstOrNull { it.contextId == successorId }
        activeContextLiveLabel = targetInfo?.label ?: resolvedLabel
        activeContextPerformer = targetInfo?.performer
        detectedRotation = null
        blocks = emptyList()
        getSharedPreferences("kaijutsu_conn", MODE_PRIVATE)
            .edit()
            .putString("last_context_id", successorId)
            .putString("last_context_label", resolvedLabel)
            .apply()
        draftWasDictated = carriedDictated
        draftText = carriedDraft
        saveContextDraft(successorId, carriedDraft)
        draftPhase = if (carriedDraft.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
        refreshTranscript(successorId, resetBaseline = true)
    }

    private fun handleIncomingIntent(intent: Intent?) {
        if (intent == null) return
        when (intent.action) {
            Intent.ACTION_VIEW -> {
                val uri = intent.data ?: return
                if (uri.scheme == "kaijutsu") {
                    when (uri.host) {
                        "ask" -> selectedTab = RootTab.Ledger
                        "pair" -> {
                            PairUriParser.parse(uri.toString())?.let { parsed ->
                                applyScannedServer(parsed)
                            }
                        }
                        "context" -> {
                            val requested = uri.pathSegments.firstOrNull()?.trim()
                            if (!requested.isNullOrEmpty()) {
                                val known = contexts.firstOrNull { it.contextId == requested }
                                if (known != null) {
                                    switchActiveContext(known.contextId, known.label)
                                } else {
                                    // Defer until contexts load so bogus deep links cannot hijack activeContextId.
                                    pendingDeepLinkContextId = requested
                                }
                                selectedTab = RootTab.Chat
                            }
                        }
                    }
                }
            }
            Intent.ACTION_SEND -> {
                if (intent.type == "text/plain") {
                    val shared = intent.getStringExtra(Intent.EXTRA_TEXT)?.trim()
                    if (!shared.isNullOrBlank()) {
                        closeMicPreservingDraft()
                        editRevision += 1
                        draftText = if (draftText.isBlank()) shared else "$draftText\n$shared"
                        activeContextId?.let { saveContextDraft(it, draftText) }
                        if (draftPhase !is DraftPhaseUi.Sending &&
                            draftPhase !is DraftPhaseUi.OutcomeUnknown &&
                            draftPhase !is DraftPhaseUi.DestinationRotated
                        ) {
                            draftPhase = DraftPhaseUi.Draft
                        }
                        selectedTab = RootTab.Chat
                    }
                }
            }
        }
    }

    private fun onRequestStartListening() {
        if (draftPhase is DraftPhaseUi.Sending ||
            draftPhase is DraftPhaseUi.OutcomeUnknown ||
            draftPhase is DraftPhaseUi.DestinationRotated
        ) {
            return
        }
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
            == PackageManager.PERMISSION_GRANTED
        ) {
            startListeningInternal()
        } else {
            pendingMicAction = "listen"
            requestMicPermission.launch(Manifest.permission.RECORD_AUDIO)
        }
    }

    private fun onRequestStartClipRecording() {
        if (audioClipRecorder.state.value is ClipCaptureState.Sending) return
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
            == PackageManager.PERMISSION_GRANTED
        ) {
            startClipRecordingInternal()
        } else {
            pendingMicAction = "clip"
            requestMicPermission.launch(Manifest.permission.RECORD_AUDIO)
        }
    }

    private fun startClipRecordingInternal() {
        if (audioClipRecorder.state.value is ClipCaptureState.Sending) return
        // Invariant: stop speaker, audio monitor, and STT mic BEFORE opening AudioRecord.
        closeMicPreservingDraft()
        speechPlayer.stopImmediately()
        audioMonitorPlayer.stopImmediately()
        clipMediaVolumeWarning = null
        audioClipRecorder.start().onFailure { err ->
            Toast.makeText(
                this,
                "Unable to start recording: ${err.message ?: "mic unavailable"}",
                Toast.LENGTH_SHORT,
            ).show()
        }
    }

    private fun toggleStagedClipPreview() {
        val staged = audioClipRecorder.state.value as? ClipCaptureState.Staged ?: return
        if (audioMonitorPlayer.playbackProgress.value?.label == WavClipCodec.PREVIEW_LABEL) {
            audioMonitorPlayer.stopImmediately()
            return
        }
        speechPlayer.stopImmediately()
        val (volCur, volMax) = audioMonitorPlayer.mediaVolumeRatio()
        clipMediaVolumeWarning = when {
            volCur <= 0 -> "Media volume muted (0/$volMax) — turn volume up to hear preview"
            volCur == 1 && volMax >= 10 -> "Media volume very low ($volCur/$volMax)"
            else -> null
        }
        val preview = WavClipCodec.buildLocalPreview(staged.clip)
        audioMonitorPlayer.enqueueExclusive(preview.frame)
    }

    private fun uploadStagedAudioClip(triggerTurn: Boolean) {
        val staged = audioClipRecorder.state.value as? ClipCaptureState.Staged ?: return
        val ctx = activeContextId
        val handle = sessionHandle.get()
        if (ctx.isNullOrBlank() || handle == 0L || !NativeBridge.isLoaded) {
            Toast.makeText(this, "Connect to a server before uploading clips", Toast.LENGTH_SHORT).show()
            return
        }
        val clip = staged.clip
        val caption = if (triggerTurn) draftText.trim() else ""
        audioMonitorPlayer.stopImmediately()
        audioClipRecorder.markSending(
            clip,
            label = if (triggerTurn) "Sending audio clip" else "Saving audio clip",
        )
        lifecycleScope.launch {
            try {
                val raw = withContext(Dispatchers.IO) {
                    NativeBridge.uploadAudioClip(handle, ctx, clip.activeWavBytes, caption, triggerTurn)
                }
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                if (root?.get("ok")?.jsonPrimitive?.content == "true") {
                    audioClipRecorder.discard()
                    clipMediaVolumeWarning = null
                    if (triggerTurn && caption.isNotEmpty() && activeContextId == ctx && draftText.trim() == caption) {
                        draftText = ""
                        partialText = ""
                        draftWasDictated = false
                        draftsByContext.remove(ctx)
                        dictatedByContext.remove(ctx)
                        draftPhase = DraftPhaseUi.Idle
                    }
                    refreshTranscriptSuspend(handle, ctx, resetBaseline = false)
                    val durLabel = WavClipCodec.formatDuration(clip.durationMs)
                    val hashShort = root["hash"]?.jsonPrimitive?.content?.take(8).orEmpty()
                    val toastMsg = if (triggerTurn) {
                        "Sent audio clip ($durLabel)"
                    } else {
                        "Saved audio ($durLabel) to kernel CAS${if (hashShort.isNotEmpty()) " · $hashShort" else ""} (not shared)"
                    }
                    Toast.makeText(this@MainActivity, toastMsg, Toast.LENGTH_SHORT).show()
                } else {
                    audioClipRecorder.restoreStaged(clip)
                    val err = root?.get("error")?.jsonPrimitive?.content ?: "upload failed"
                    Toast.makeText(this@MainActivity, "Clip upload failed: $err", Toast.LENGTH_LONG).show()
                }
            } catch (ce: CancellationException) {
                audioClipRecorder.restoreStaged(clip)
                throw ce
            } catch (t: Throwable) {
                audioClipRecorder.restoreStaged(clip)
                Toast.makeText(
                    this@MainActivity,
                    "Clip upload error: ${t.message ?: "unknown"}",
                    Toast.LENGTH_LONG,
                ).show()
            }
        }
    }

    private fun uploadStagedMidiClip(triggerTurn: Boolean) {
        val clip = usbMidiManager.state.value.stagedClip ?: return
        val ctx = activeContextId
        val handle = sessionHandle.get()
        if (ctx.isNullOrBlank() || handle == 0L || !NativeBridge.isLoaded) {
            Toast.makeText(this, "Connect to a server before uploading MIDI", Toast.LENGTH_SHORT).show()
            return
        }
        val userNote = if (triggerTurn) draftText.trim() else ""
        val combinedPrompt = if (triggerTurn) {
            if (userNote.isNotEmpty()) "$userNote\n\n${clip.summaryPrompt}" else clip.summaryPrompt
        } else {
            ""
        }
        usbMidiManager.markUploading(if (triggerTurn) "Sending MIDI clip" else "Saving MIDI clip")
        lifecycleScope.launch {
            try {
                val raw = withContext(Dispatchers.IO) {
                    NativeBridge.uploadMidiClip(
                        handle = handle,
                        contextId = ctx,
                        midiBytes = clip.smfBytes,
                        durationMs = clip.durationMs,
                        summaryPrompt = combinedPrompt,
                        triggerTurn = triggerTurn,
                    )
                }
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                if (root?.get("ok")?.jsonPrimitive?.content == "true") {
                    usbMidiManager.discardStagedClip()
                    if (triggerTurn && userNote.isNotEmpty() && activeContextId == ctx && draftText.trim() == userNote) {
                        draftText = ""
                        partialText = ""
                        draftWasDictated = false
                        draftsByContext.remove(ctx)
                        dictatedByContext.remove(ctx)
                        draftPhase = DraftPhaseUi.Idle
                    }
                    refreshTranscriptSuspend(handle, ctx, resetBaseline = false)
                    val hashShort = root["hash"]?.jsonPrimitive?.content?.take(8).orEmpty()
                    val toastMsg = if (triggerTurn) {
                        "Sent MIDI clip (${clip.noteCount} notes)"
                    } else {
                        "Saved MIDI (${clip.noteCount} notes) to kernel CAS${if (hashShort.isNotEmpty()) " · $hashShort" else ""} (not shared)"
                    }
                    Toast.makeText(this@MainActivity, toastMsg, Toast.LENGTH_SHORT).show()
                } else {
                    usbMidiManager.clearUploading()
                    val err = root?.get("error")?.jsonPrimitive?.content ?: "upload failed"
                    Toast.makeText(this@MainActivity, "MIDI upload failed: $err", Toast.LENGTH_LONG).show()
                }
            } catch (ce: CancellationException) {
                usbMidiManager.clearUploading()
                throw ce
            } catch (t: Throwable) {
                usbMidiManager.clearUploading()
                Toast.makeText(
                    this@MainActivity,
                    "MIDI upload error: ${t.message ?: "unknown"}",
                    Toast.LENGTH_LONG,
                ).show()
            }
        }
    }

    private fun uploadStagedImage(triggerTurn: Boolean) {
        val staged = imageState.staged ?: return
        val ctx = activeContextId
        val handle = sessionHandle.get()
        if (ctx.isNullOrBlank() || handle == 0L || !NativeBridge.isLoaded) {
            Toast.makeText(this, "Connect to a server before uploading images", Toast.LENGTH_SHORT).show()
            return
        }
        val caption = if (triggerTurn) draftText.trim() else ""
        imageState = imageState.copy(
            uploadingLabel = if (triggerTurn) "Sending photo" else "Saving photo",
        )
        lifecycleScope.launch {
            try {
                val raw = withContext(Dispatchers.IO) {
                    NativeBridge.uploadImageClip(
                        handle = handle,
                        contextId = ctx,
                        imageBytes = staged.jpegBytes,
                        caption = caption,
                        triggerTurn = triggerTurn,
                    )
                }
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                if (root?.get("ok")?.jsonPrimitive?.content == "true") {
                    imageState = ImageAttachmentState()
                    if (triggerTurn && caption.isNotEmpty() && activeContextId == ctx && draftText.trim() == caption) {
                        draftText = ""
                        partialText = ""
                        draftWasDictated = false
                        draftsByContext.remove(ctx)
                        dictatedByContext.remove(ctx)
                        draftPhase = DraftPhaseUi.Idle
                    }
                    refreshTranscriptSuspend(handle, ctx, resetBaseline = false)
                    val hashShort = root["hash"]?.jsonPrimitive?.content?.take(8).orEmpty()
                    val toastMsg = if (triggerTurn) {
                        "Sent photo (${staged.width}×${staged.height})"
                    } else {
                        "Saved photo to kernel CAS${if (hashShort.isNotEmpty()) " · $hashShort" else ""} (not shared)"
                    }
                    Toast.makeText(this@MainActivity, toastMsg, Toast.LENGTH_SHORT).show()
                } else {
                    imageState = imageState.copy(uploadingLabel = null)
                    val err = root?.get("error")?.jsonPrimitive?.content ?: "upload failed"
                    Toast.makeText(this@MainActivity, "Image upload failed: $err", Toast.LENGTH_LONG).show()
                }
            } catch (ce: CancellationException) {
                imageState = imageState.copy(uploadingLabel = null)
                throw ce
            } catch (t: Throwable) {
                imageState = imageState.copy(uploadingLabel = null)
                Toast.makeText(
                    this@MainActivity,
                    "Image upload error: ${t.message ?: "unknown"}",
                    Toast.LENGTH_LONG,
                ).show()
            }
        }
    }

    private fun startListeningInternal() {
        val engine = speechEngine ?: return
        if (draftPhase is DraftPhaseUi.Sending ||
            draftPhase is DraftPhaseUi.OutcomeUnknown ||
            draftPhase is DraftPhaseUi.DestinationRotated
        ) {
            return
        }
        // Invariant: stop speaker playback and clip recorder BEFORE opening the STT mic.
        audioClipRecorder.stop()
        speechPlayer.stopImmediately()
        audioMonitorPlayer.stopImmediately()
        val previousJob = listenJob

        val capId = nextCaptureId
        nextCaptureId += 1
        activeCaptureId = capId
        activeCaptureEditRevision = editRevision
        partialText = ""
        draftPhase = DraftPhaseUi.Listening(captureId = capId)

        listenJob = lifecycleScope.launch {
            // Ensure prior recognizer flow fully closed its AudioSource before reopening.
            previousJob?.cancelAndJoin()
            try {
                engine.listen().collect { event ->
                    if (activeCaptureId != capId) return@collect
                    when (event) {
                        is SpeechEvent.Partial -> {
                            if (activeCaptureEditRevision == editRevision) {
                                partialText = event.text.trim()
                            }
                        }
                        is SpeechEvent.FinalSegment -> {
                            // Invariant: late finals cannot overwrite manual edits; silence NEVER sends.
                            if (activeCaptureEditRevision == editRevision) {
                                val trimmed = event.text.trim()
                                if (trimmed.isNotEmpty()) {
                                    draftWasDictated = true
                                    draftText = if (draftText.isBlank()) trimmed else "$draftText $trimmed"
                                    activeContextId?.let { saveContextDraft(it, draftText) }
                                }
                                partialText = ""
                            }
                        }
                        is SpeechEvent.Error -> {
                            closeMicPreservingDraft()
                        }
                        SpeechEvent.Completed -> {
                            closeMicPreservingDraft()
                        }
                        is SpeechEvent.AudioLevel -> Unit
                    }
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (_: Throwable) {
                closeMicPreservingDraft()
            }
        }
    }

    private fun closeMicPreservingDraft() {
        listenJob?.cancel()
        listenJob = null
        if (partialText.isNotBlank() && activeCaptureEditRevision == editRevision) {
            draftWasDictated = true
            draftText = if (draftText.isBlank()) partialText else "$draftText $partialText"
            activeContextId?.let { saveContextDraft(it, draftText) }
        }
        partialText = ""
        if (draftPhase is DraftPhaseUi.Listening || draftPhase is DraftPhaseUi.Transcribing) {
            draftPhase = if (draftText.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
        }
    }

    private fun generateDeviceKey() {
        if (!NativeBridge.isLoaded) return
        val keyComment = DeviceIdentity.sshKeyComment(this)
        lifecycleScope.launch {
            val raw = withContext(Dispatchers.IO) {
                NativeBridge.generateKeypair(keyComment)
            }
            val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: return@launch
            if (root["ok"]?.jsonPrimitive?.content == "true") {
                val kp = json.decodeFromString<KeypairMaterial>(root["data"].toString())
                runCatching { vault.storeKeypair(kp) }.onSuccess {
                    publicKeyOpenssh = kp.publicKeyOpenssh
                    fingerprint = kp.fingerprint
                }.onFailure { e ->
                    connectionSummary = "Keystore error: ${e.message}"
                }
            }
        }
    }

    private fun applyScannedServer(server: SavedServer) {
        savedServers = profileStore.upsert(server)
        prefillServer = server
        prefillVersion += 1
        tailscaleStatus = TailscaleDetector.detect(this)
        showPairingSheet = true
        Toast.makeText(this, "Loaded ${server.displayTitle}", Toast.LENGTH_SHORT).show()
    }

    private fun scanPairingQr() {
        val options = GmsBarcodeScannerOptions.Builder()
            .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
            .enableAutoZoom()
            .build()
        val scanner = GmsBarcodeScanning.getClient(this, options)
        scanner.startScan()
            .addOnSuccessListener { barcode ->
                val raw = barcode.rawValue?.trim().orEmpty()
                val parsed = PairUriParser.parse(raw)
                if (parsed != null) {
                    applyScannedServer(parsed)
                } else {
                    Toast.makeText(this, "Not a kaijutsu://pair QR code", Toast.LENGTH_LONG).show()
                }
            }
            .addOnFailureListener { e ->
                Toast.makeText(this, "QR scan unavailable: ${e.message}", Toast.LENGTH_LONG).show()
            }
    }

    private fun connectToServer(
        host: String,
        port: Int,
        username: String,
        pinnedFingerprint: String? = null,
    ) {
        if (!NativeBridge.isLoaded) {
            connectionSummary = "Native library not built yet (run android/scripts/build-rust-arm64.sh)"
            return
        }
        val pem = runCatching { vault.loadPrivateKeyOpenssh() }.getOrElse { e ->
            connectionSummary = "Keystore unlock failed (${e.message}); regenerate device key"
            return
        } ?: return

        lifecycleScope.launch {
            sessionMutex.withLock {
                // Stop previous poll loops before replacing session handle.
                pollJob?.cancelAndJoin()
                pollJob = null
                audioPollJob?.cancelAndJoin()
                audioPollJob = null
                surfacePollJob?.cancelAndJoin()
                surfacePollJob = null
                audioMonitorPlayer.stopImmediately()

                val fpSuffix = fingerprint?.removePrefix("SHA256:")?.take(6) ?: "dev"
                val cfg = MobileConnectConfig(
                    host = host,
                    port = port,
                    username = username,
                    privateKeyOpenssh = pem,
                    knownHostsPath = vault.knownHostsPath,
                    casCacheDir = cacheDir.resolve("cas").absolutePath,
                    pinnedFingerprint = pinnedFingerprint,
                    surfaceInstance = "${Build.MODEL}-$fpSuffix",
                    surfaceLabel = deviceDisplayNameCached,
                )
                invalidateTranscriptDisplay()
                val prevHandle = sessionHandle.getAndSet(0L)
                val raw = withContext(Dispatchers.IO) {
                    if (prevHandle != 0L) NativeBridge.disconnect(prevHandle)
                    NativeBridge.connect(json.encodeToString(cfg))
                }
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                if (root?.get("ok")?.jsonPrimitive?.content == "true") {
                    val newHandle = root["data"]?.jsonPrimitive?.content?.toLongOrNull() ?: 0L
                    sessionHandle.set(newHandle)
                    if (audioMonitorEnabled) {
                        withContext(Dispatchers.IO) {
                            NativeBridge.setAudioMonitorEnabled(newHandle, true)
                        }
                    }
                    pushAudioTelemetryToRust(audioMonitorPlayer.hardwareMetrics.value, manualNudgeMs)
                    connectionSummary = "Connecting to $host:$port…"
                    startLivePollLoop(host, port)
                    startAudioPollLoop(newHandle)
                    startSurfacePollLoop(newHandle)
                    pushSurfaceState()
                } else {
                    connectionSummary = "Connect failed: ${root?.get("error")?.jsonPrimitive?.content ?: "invalid native reply"}"
                }
            }
        }
    }

    private fun startLivePollLoop(host: String, port: Int) {
        pollJob?.cancel()
        pollJob = lifecycleScope.launch {
            var hydratedOnce = false
            var ticksSinceContextRefresh = 0
            while (isActive) {
                val handle = sessionHandle.get()
                if (handle == 0L) break

                val stateRaw = withContext(Dispatchers.IO) {
                    NativeBridge.connectionState(handle)
                }
                val root = runCatching { json.parseToJsonElement(stateRaw).jsonObject }.getOrNull()
                if (root?.get("ok")?.jsonPrimitive?.content == "true") {
                    val data = root["data"]?.jsonObject
                    val state = data?.get("state")?.jsonPrimitive?.content
                    if (state != "connected") appliedTranscriptToken = null
                    when (state) {
                        "connected" -> {
                            isConnectedLive = true
                            val who = data["principal_name"]?.jsonPrimitive?.content
                            connectionSummary = if (!who.isNullOrBlank()) {
                                "Connected ($who)"
                            } else {
                                "Connected to $host:$port"
                            }
                            if (!hydratedOnce) {
                                // Wait up to 1000ms for whoami so principal_name is populated.
                                withContext(Dispatchers.IO) {
                                    NativeBridge.waitConnected(handle, 1000L)
                                }
                                refreshContextsAndAutoSelectSuspend(handle)
                                refreshAsksSuspend(handle, false)
                                hydratedOnce = true
                                ticksSinceContextRefresh = 0
                            } else {
                                activeContextId?.let {
                                    refreshTranscriptSuspend(handle, it, resetBaseline = false, periodic = true)
                                }
                                refreshAsksSuspend(handle, false)
                                refreshBeatStateSuspend(handle)
                                ticksSinceContextRefresh += 1
                                if (ticksSinceContextRefresh >= 3) {
                                    refreshContextsSuspend(handle)
                                    ticksSinceContextRefresh = 0
                                }
                            }
                        }
                        "connecting" -> {
                            isConnectedLive = false
                            val attempt = data["attempt"]?.jsonPrimitive?.content ?: "1"
                            connectionSummary = "Connecting to $host:$port (attempt $attempt)…"
                        }
                        "cooldown" -> {
                            isConnectedLive = false
                            val err = data["last_error"]?.jsonPrimitive?.content ?: "retrying"
                            connectionSummary = "Retrying ($err)"
                            hydratedOnce = false
                        }
                        "suspended" -> {
                            isConnectedLive = false
                            connectionSummary = "Suspended"
                            hydratedOnce = false
                        }
                        "terminal" -> {
                            isConnectedLive = false
                            val reason = data["reason"]?.jsonPrimitive?.content ?: "failed"
                            connectionSummary = "Disconnected: $reason"
                            break
                        }
                        else -> {
                            isConnectedLive = false
                            if (state != null) connectionSummary = state
                        }
                    }
                } else {
                    appliedTranscriptToken = null
                }
                delay(1500L)
            }
        }
    }

    private fun applyContextList(list: List<MobileContextSummary>) {
        val currentId = activeContextId
        val prevLive = currentId?.let { id ->
            contexts.firstOrNull { it.contextId == id && !it.archived }
        }
        contexts = list
        if (currentId == null) {
            detectedRotation = null
            return
        }
        val current = list.firstOrNull { it.contextId == currentId }
        if (current != null && !current.archived) {
            if (current.label.isNotBlank()) {
                activeContextLabel = current.label
                activeContextLiveLabel = current.label
            }
            activeContextPerformer = current.performer
            detectedRotation = null
        } else if (currentId !in dismissedRotationContexts) {
            detectedRotation = ContextRotation.findRotatedSuccessor(
                contexts = list,
                currentContextId = currentId,
                previousLiveLabel = prevLive?.label ?: activeContextLiveLabel ?: activeContextLabel,
                previousPerformer = prevLive?.performer ?: activeContextPerformer,
            )
        } else {
            detectedRotation = null
        }
    }

    private suspend fun refreshContextsSuspend(handle: Long): List<MobileContextSummary>? {
        val raw = withContext(Dispatchers.IO) { NativeBridge.listContexts(handle) }
        val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: return null
        if (root["ok"]?.jsonPrimitive?.content != "true") return null
        val list = runCatching {
            json.decodeFromString<List<MobileContextSummary>>(root["data"].toString())
        }.getOrNull() ?: return null
        applyContextList(list)
        withContext(Dispatchers.IO) {
            localStateStore.saveContexts(list)
        }
        return list
    }

    private suspend fun refreshContextsAndAutoSelectSuspend(handle: Long) {
        val list = refreshContextsSuspend(handle) ?: return

        val deepLinkTarget = pendingDeepLinkContextId?.let { req ->
            list.firstOrNull { it.contextId == req }
        }
        if (deepLinkTarget != null) {
            pendingDeepLinkContextId = null
            switchActiveContext(deepLinkTarget.contextId, deepLinkTarget.label)
            return
        }
        pendingDeepLinkContextId = null

        if (activeContextId == null) {
            val connPrefs = getSharedPreferences("kaijutsu_conn", MODE_PRIVATE)
            val savedContextId = connPrefs.getString("last_context_id", null)
            val savedContextLabel = connPrefs.getString("last_context_label", null)
            val preferred = ContextRotation.resolveInitialContext(
                contexts = list,
                savedContextId = savedContextId,
                savedContextLabel = savedContextLabel,
            )
            if (preferred != null) {
                activeContextId = preferred.contextId
                activeContextLabel = preferred.label
                activeContextLiveLabel = preferred.label
                activeContextPerformer = preferred.performer
                detectedRotation = null
                connPrefs.edit()
                    .putString("last_context_id", preferred.contextId)
                    .putString("last_context_label", preferred.label)
                    .apply()
                refreshTranscriptSuspend(handle, preferred.contextId, resetBaseline = true)
            }
        } else {
            activeContextId?.let { refreshTranscriptSuspend(handle, it, resetBaseline = true) }
        }
    }

    private fun invalidateTranscriptDisplay() {
        transcriptGeneration += 1
        appliedTranscriptToken = null
        lastCachedTranscript = null
    }

    private fun isTranscriptTarget(handle: Long, contextId: String, generation: Long): Boolean =
        handle == sessionHandle.get() && contextId == activeContextId && generation == transcriptGeneration

    private suspend fun refreshTranscriptSuspend(
        handle: Long,
        contextId: String,
        resetBaseline: Boolean,
        periodic: Boolean = false,
    ) {
        val generation = transcriptGeneration
        transcriptMutex.withLock {
            if (!isTranscriptTarget(handle, contextId, generation)) return@withLock
            val reset = resetBaseline || (periodic && resetTranscriptOnWake)
            val poll = periodic && !reset && isForegrounded.get()
            val token = if (poll) appliedTranscriptToken else null
            if (!poll) appliedTranscriptToken = null
            val raw = withContext(Dispatchers.IO) {
                if (poll) NativeBridge.pollTranscript(handle, contextId, token)
                else NativeBridge.refreshTranscript(handle, contextId, reset)
            }
            if (!isTranscriptTarget(handle, contextId, generation)) return@withLock
            val result = json.decodeTranscriptReply(raw)
            if (result == TranscriptReply.Unchanged && token != null) return@withLock

            appliedTranscriptToken = null
            val snap = (result as? TranscriptReply.Snapshot)?.value ?: return@withLock
            if (snap.contextId != contextId) return@withLock
            if (blocks != snap.blocks) blocks = snap.blocks

            // An equal offline snapshot does not count as a live cache write.
            if (lastCachedTranscript != snap.blocks) {
                withContext(Dispatchers.IO) {
                    localStateStore.saveTranscript(contextId, snap.blocks)
                }
                if (!isTranscriptTarget(handle, contextId, generation)) return@withLock
                lastCachedTranscript = snap.blocks
            }
            if (reset) resetTranscriptOnWake = false
            if (isForegrounded.get()) appliedTranscriptToken = snap.refreshToken

            // Invariant: never start TTS while mic is open or app is backgrounded.
            if (speakerEnabled &&
                !reset &&
                listenJob == null &&
                audioClipRecorder.state.value !is ClipCaptureState.Recording &&
                isForegrounded.get()
            ) {
                snap.freshPublicReplies.forEach { reply ->
                    speechPlayer.speak(reply.blockId, reply.text)
                }
            }
        }
    }

    private fun refreshTranscript(contextId: String, resetBaseline: Boolean) {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        val generation = transcriptGeneration
        lifecycleScope.launch {
            if (isTranscriptTarget(handle, contextId, generation)) {
                refreshTranscriptSuspend(handle, contextId, resetBaseline)
            }
        }
    }

    private fun toggleBlockFold(blockKey: String) {
        val ctx = activeContextId ?: return
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        val generation = transcriptGeneration
        lifecycleScope.launch {
            transcriptMutex.withLock {
                if (!isTranscriptTarget(handle, ctx, generation)) return@withLock
                appliedTranscriptToken = null
                val raw = withContext(Dispatchers.IO) {
                    NativeBridge.toggleBlockFold(handle, ctx, blockKey)
                }
                if (!isTranscriptTarget(handle, ctx, generation)) return@withLock
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: return@withLock
                if (root["ok"]?.jsonPrimitive?.content == "true") {
                    runCatching { json.decodeFromString<List<MobileBlock>>(root["data"].toString()) }
                        .onSuccess { blocks = it }
                }
            }
        }
    }

    private fun reconcilePending(pendingId: String) {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        lifecycleScope.launch {
            val raw = withContext(Dispatchers.IO) {
                NativeBridge.reconcilePending(handle, pendingId)
            }
            val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: return@launch
            if (root["ok"]?.jsonPrimitive?.content == "true") {
                val data = root["data"]?.jsonObject ?: return@launch
                when (data["outcome"]?.jsonPrimitive?.content) {
                    "confirmed_sent" -> {
                        draftText = ""
                        partialText = ""
                        activeContextId?.let { draftsByContext.remove(it) }
                        draftPhase = DraftPhaseUi.Sent(data["block_id"]?.jsonPrimitive?.content ?: "")
                        activeContextId?.let { refreshTranscript(it, resetBaseline = false) }
                    }
                    "not_found" -> {
                        draftPhase = DraftPhaseUi.Draft
                    }
                    "destination_rotated" -> {
                        draftPhase = DraftPhaseUi.DestinationRotated(
                            oldContextId = data["old_context_id"]?.jsonPrimitive?.content ?: (activeContextId ?: ""),
                            successorId = data["successor_id"]?.jsonPrimitive?.content,
                            successorLabel = data["successor_label"]?.jsonPrimitive?.content,
                        )
                    }
                }
            }
        }
    }

    private fun refreshContexts() {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        lifecycleScope.launch {
            refreshContextsSuspend(handle)
        }
    }

    private suspend fun refreshAsksSuspend(handle: Long, includeHistory: Boolean) {
        val raw = withContext(Dispatchers.IO) {
            NativeBridge.listAsks(handle, includeHistory)
        }
        val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: return
        if (root["ok"]?.jsonPrimitive?.content == "true") {
            runCatching { json.decodeFromString<List<MobileAskRow>>(root["data"].toString()) }
                .onSuccess { list ->
                    asks = list
                    if (::ledgerAlertNotifier.isInitialized) {
                        val lookingAtLedger = isForegrounded.get() && selectedTab == RootTab.Ledger
                        ledgerAlertNotifier.onAsksUpdated(list, suppressVisualPost = lookingAtLedger)
                    }
                }
        }
    }

    private fun refreshAsks(includeHistory: Boolean) {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        lifecycleScope.launch {
            refreshAsksSuspend(handle, includeHistory)
        }
    }

    private fun sendCurrentDraft() {
        // Guard against double-send, active mic, un-reconciled OutcomeUnknown, or unconfirmed rotation.
        if (draftPhase !is DraftPhaseUi.Draft) return
        val ctx = activeContextId ?: return
        val text = draftText.trim()
        val inputSource = if (draftWasDictated) "android-speech" else ""
        val handle = sessionHandle.get()
        if (text.isEmpty() || handle == 0L || !NativeBridge.isLoaded) return
        draftPhase = DraftPhaseUi.Sending(pendingId = "inflight")
        lifecycleScope.launch {
            try {
                val raw = withContext(Dispatchers.IO) {
                    NativeBridge.sendMessage(handle, ctx, text, inputSource)
                }
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                if (root?.get("ok")?.jsonPrimitive?.content == "true") {
                    val data = root["data"]?.jsonObject
                    when (data?.get("outcome")?.jsonPrimitive?.content) {
                        "sent" -> {
                            // Only clear draft if the user has not typed new text while send was in flight.
                            if (activeContextId == ctx && draftText.trim() == text) {
                                draftText = ""
                                partialText = ""
                                draftWasDictated = false
                                draftsByContext.remove(ctx)
                                dictatedByContext.remove(ctx)
                                draftPhase = DraftPhaseUi.Sent(data["block_id"]?.jsonPrimitive?.content ?: "")
                            } else {
                                draftsByContext.remove(ctx)
                                dictatedByContext.remove(ctx)
                                draftPhase = if (draftText.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
                            }
                            refreshTranscriptSuspend(handle, ctx, resetBaseline = false)
                        }
                        "outcome_unknown" -> {
                            draftPhase = DraftPhaseUi.OutcomeUnknown(
                                pendingId = data["pending_id"]?.jsonPrimitive?.content ?: "",
                                reason = data["reason"]?.jsonPrimitive?.content ?: "disconnected",
                            )
                        }
                        "destination_rotated" -> {
                            draftPhase = DraftPhaseUi.DestinationRotated(
                                oldContextId = data["old_context_id"]?.jsonPrimitive?.content ?: ctx,
                                successorId = data["successor_id"]?.jsonPrimitive?.content,
                                successorLabel = data["successor_label"]?.jsonPrimitive?.content,
                            )
                        }
                        "rejected" -> {
                            val msg = data["message"]?.jsonPrimitive?.content ?: "rejected"
                            connectionSummary = "Send rejected: $msg"
                            draftPhase = if (draftText.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
                        }
                        else -> {
                            draftPhase = if (draftText.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
                        }
                    }
                } else {
                    val err = root?.get("error")?.jsonPrimitive?.content
                    if (!err.isNullOrBlank()) connectionSummary = "Send error: $err"
                    draftPhase = if (draftText.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (t: Throwable) {
                connectionSummary = "Send error: ${t.message}"
                draftPhase = if (draftText.isBlank()) DraftPhaseUi.Idle else DraftPhaseUi.Draft
            }
        }
    }

    private fun decideAsk(requestId: String, actionJson: String, reason: String) {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        lifecycleScope.launch {
            withContext(Dispatchers.IO) {
                NativeBridge.decideAsk(handle, requestId, actionJson, reason)
            }
            refreshAsksSuspend(handle, false)
        }
    }

    private fun toggleAudioMonitor() {
        val next = !audioMonitorEnabled
        audioMonitorEnabled = next
        if (!next) {
            audioMonitorPlayer.stopImmediately()
        }
        val handle = sessionHandle.get()
        if (handle != 0L && NativeBridge.isLoaded) {
            lifecycleScope.launch(Dispatchers.IO) {
                NativeBridge.setAudioMonitorEnabled(handle, next)
            }
        }
    }

    private fun startAudioPollLoop(handle: Long) {
        audioPollJob?.cancel()
        audioPollJob = lifecycleScope.launch(Dispatchers.IO) {
            while (isActive && sessionHandle.get() == handle) {
                val frameBytes = NativeBridge.pollAudioEvent(handle, 400L) ?: continue
                when (val frame = AudioFrameParser.parse(frameBytes)) {
                    is AudioFrame.PlayPcm -> {
                        if (isForegrounded.get()) {
                            audioMonitorPlayer.enqueue(frame)
                        }
                    }
                    AudioFrame.Flush -> audioMonitorPlayer.flush()
                    is AudioFrame.Error -> {
                        // Surface only on explicit taps; monitor errors stay non-intrusive.
                    }
                }
            }
        }
    }

    private fun readBatteryStatus(): Pair<Int, Boolean> {
        val bm = getSystemService(BATTERY_SERVICE) as? BatteryManager ?: return (-1 to false)
        val pct = runCatching {
            val raw = bm.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY)
            if (raw in 0..100) raw else -1
        }.getOrDefault(-1)
        val charging = runCatching { bm.isCharging }.getOrDefault(false)
        return pct to charging
    }

    private fun buildSurfaceStateWire(): SurfaceStateWire {
        val (batteryPct, charging) = readBatteryStatus()
        val mode = when {
            !isForegrounded.get() -> "background"
            selectedTab == RootTab.Stand -> if (standLiveSnapshot.subMode == "watch") "stand_watch" else "stand_music"
            selectedTab == RootTab.Contexts -> "contexts"
            selectedTab == RootTab.Ledger -> "ledger"
            else -> "chat"
        }
        val readingWire = when (standReadingMode) {
            StandReadingMode.Off -> "off"
            StandReadingMode.Color -> "color"
            StandReadingMode.BlackWhite -> "black_white"
        }
        return SurfaceStateWire(
            mode = mode,
            contextId = activeContextId,
            contextLabel = activeContextLabel.takeIf { it.isNotBlank() },
            activeChartKey = standLiveSnapshot.activeChartKey,
            activeChartTitle = standLiveSnapshot.activeChartTitle,
            activePart = standLiveSnapshot.activePart,
            currentPage = standLiveSnapshot.currentPage,
            totalPages = standLiveSnapshot.totalPages,
            pinned = standLiveSnapshot.pinned,
            staffScalePct = staffScalePct,
            readingMode = readingWire,
            brightnessMode = standBrightnessMode.prefValue,
            audioMonitorEnabled = audioMonitorEnabled,
            remoteMicArmed = remoteMicArmed && selectedTab == RootTab.Stand,
            recording = audioClipRecorder.state.value is ClipCaptureState.Recording,
            batteryPct = batteryPct,
            charging = charging,
            displayHz = displayHzCached,
        )
    }

    private fun pushSurfaceState() {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        val payload = json.encodeToString(buildSurfaceStateWire())
        lifecycleScope.launch(Dispatchers.IO) {
            runCatching { NativeBridge.updateSurfaceState(handle, payload) }
        }
    }

    private fun startSurfacePollLoop(handle: Long) {
        surfacePollJob?.cancel()
        surfacePollJob = lifecycleScope.launch(Dispatchers.IO) {
            var lastBatteryPushMs = SystemClock.elapsedRealtime()
            while (isActive && sessionHandle.get() == handle) {
                val now = SystemClock.elapsedRealtime()
                if (now - lastBatteryPushMs >= 60_000L) {
                    lastBatteryPushMs = now
                    val snap = withContext(Dispatchers.Main) { buildSurfaceStateWire() }
                    runCatching { NativeBridge.updateSurfaceState(handle, json.encodeToString(snap)) }
                }
                val raw = NativeBridge.pollSurfaceCommand(handle, 500L)
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: continue
                if (root["ok"]?.jsonPrimitive?.content != "true") continue
                val data = root["data"] as? kotlinx.serialization.json.JsonObject ?: continue
                val cueId = data["cue_id"]?.jsonPrimitive?.content ?: continue
                val cmd = data["command"] as? kotlinx.serialization.json.JsonObject ?: continue
                val reply = withContext(Dispatchers.Main) {
                    handleIncomingSurfaceCommand(cmd)
                }
                runCatching {
                    NativeBridge.replySurfaceCommand(handle, cueId, json.encodeToString(reply))
                }
            }
        }
    }

    private fun handleIncomingSurfaceCommand(
        cmd: kotlinx.serialization.json.JsonObject,
    ): SurfaceCommandReplyWire {
        // Local safety gate 1: remote control applies ONLY while in Stand Mode in foreground.
        if (!isForegrounded.get() || selectedTab != RootTab.Stand) {
            return SurfaceCommandReplyWire(
                outcome = SurfaceOutcomeWire(kind = "not_in_stand_mode"),
                state = buildSurfaceStateWire(),
            )
        }

        val kind = cmd["cmd"]?.jsonPrimitive?.content.orEmpty()
        val prefs = getSharedPreferences("kaijutsu_conn", MODE_PRIVATE)
        val outcome: SurfaceOutcomeWire = when (kind) {
            "open_context" -> {
                val target = cmd["target"]?.jsonPrimitive?.content?.trim().orEmpty()
                val match = contexts.firstOrNull {
                    it.contextId.equals(target, ignoreCase = true) ||
                        it.label.equals(target, ignoreCase = true)
                }
                if (match == null) {
                    SurfaceOutcomeWire("rejected", "context '$target' not found")
                } else {
                    switchActiveContext(match.contextId, match.label)
                    SurfaceOutcomeWire("applied", match.label)
                }
            }
            "select_chart" -> {
                val chartKey = cmd["chart_key"]?.jsonPrimitive?.content?.trim().orEmpty()
                val force = cmd["force"]?.jsonPrimitive?.content == "true"
                if (standLiveSnapshot.pinned && !force) {
                    SurfaceOutcomeWire("held_local", "chart is pinned locally")
                } else {
                    remoteSignalSeq += 1L
                    remoteChartSignal = remoteSignalSeq to chartKey.ifBlank { "latest" }
                    SurfaceOutcomeWire("applied")
                }
            }
            "select_part" -> {
                val voiceId = cmd["voice_id"]?.jsonPrimitive?.content?.trim().orEmpty()
                remoteSignalSeq += 1L
                remoteVoiceSignal = remoteSignalSeq to voiceId.takeIf { it.isNotBlank() }
                SurfaceOutcomeWire("applied", voiceId.ifBlank { "Full Score" })
            }
            "turn_page" -> {
                val targetObj = cmd["target"] as? kotlinx.serialization.json.JsonObject
                val pageKind = targetObj?.get("kind")?.jsonPrimitive?.content.orEmpty()
                val action = when (pageKind) {
                    "next" -> "next"
                    "prev" -> "prev"
                    "page" -> targetObj?.get("page")?.jsonPrimitive?.content ?: "1"
                    else -> null
                }
                if (action == null) {
                    SurfaceOutcomeWire("rejected", "invalid page target")
                } else {
                    remoteSignalSeq += 1L
                    remotePageSignal = remoteSignalSeq to action
                    SurfaceOutcomeWire("applied")
                }
            }
            "set_pinned" -> {
                val pinned = cmd["pinned"]?.jsonPrimitive?.content == "true"
                remoteSignalSeq += 1L
                remotePinSignal = remoteSignalSeq to pinned
                SurfaceOutcomeWire("applied")
            }
            "show_cue" -> {
                val text = cmd["text"]?.jsonPrimitive?.content?.trim().orEmpty()
                val secs = cmd["duration_secs"]?.jsonPrimitive?.content?.toIntOrNull()?.coerceIn(0, 120) ?: 8
                if (text.isBlank()) {
                    SurfaceOutcomeWire("rejected", "empty cue text")
                } else {
                    surfaceCueJob?.cancel()
                    surfaceCueText = text
                    val holdSecs = if (secs == 0) 8 else secs
                    surfaceCueJob = lifecycleScope.launch {
                        delay(holdSecs * 1000L)
                        surfaceCueText = null
                    }
                    SurfaceOutcomeWire("applied")
                }
            }
            "set_display" -> {
                cmd["reading_mode"]?.jsonPrimitive?.content?.let { raw ->
                    val rm = when (raw) {
                        "off" -> StandReadingMode.Off
                        "black_white", "bw" -> StandReadingMode.BlackWhite
                        else -> StandReadingMode.Color
                    }
                    standReadingMode = rm
                    prefs.edit().putString("stand_reading_mode", rm.prefValue).apply()
                }
                cmd["brightness"]?.jsonPrimitive?.content?.let { raw ->
                    val br = StandBrightnessMode.fromPref(raw)
                    standBrightnessMode = br
                    prefs.edit().putString("stand_brightness_mode", br.prefValue).apply()
                }
                cmd["staff_scale_pct"]?.jsonPrimitive?.content?.toIntOrNull()?.let { pct ->
                    val clamped = pct.coerceIn(75, 150)
                    staffScalePct = clamped
                    prefs.edit().putInt("stand_staff_scale_pct", clamped).apply()
                }
                SurfaceOutcomeWire("applied")
            }
            "set_audio_monitor" -> {
                val enabled = cmd["enabled"]?.jsonPrimitive?.content == "true"
                if (audioMonitorEnabled != enabled) {
                    toggleAudioMonitor()
                }
                SurfaceOutcomeWire("applied")
            }
            "record" -> {
                // Local safety gate 2: remote mic MUST be explicitly armed on this tablet.
                if (!remoteMicArmed) {
                    SurfaceOutcomeWire("mic_not_armed")
                } else {
                    when (cmd["op"]?.jsonPrimitive?.content) {
                        "start" -> {
                            val granted = ContextCompat.checkSelfPermission(
                                this,
                                Manifest.permission.RECORD_AUDIO,
                            ) == PackageManager.PERMISSION_GRANTED
                            if (!granted) {
                                SurfaceOutcomeWire("rejected", "RECORD_AUDIO permission not granted on tablet")
                            } else {
                                val maxSecs = cmd["max_secs"]?.jsonPrimitive?.content?.toIntOrNull()?.coerceIn(1, 60) ?: 60
                                startClipRecordingInternal()
                                remoteRecordTimeoutJob?.cancel()
                                remoteRecordTimeoutJob = lifecycleScope.launch {
                                    delay(maxSecs * 1000L)
                                    if (audioClipRecorder.state.value is ClipCaptureState.Recording) {
                                        audioClipRecorder.stop()
                                        pushSurfaceState()
                                    }
                                }
                                SurfaceOutcomeWire("applied", "recording (max ${maxSecs}s)")
                            }
                        }
                        "stop" -> {
                            remoteRecordTimeoutJob?.cancel()
                            val action = cmd["action"]?.jsonPrimitive?.content ?: "save"
                            audioClipRecorder.stop()
                            when (action) {
                                "discard" -> {
                                    audioClipRecorder.discard()
                                    SurfaceOutcomeWire("applied", "discarded")
                                }
                                "send" -> {
                                    uploadStagedAudioClip(triggerTurn = true)
                                    SurfaceOutcomeWire("applied", "uploading and sending")
                                }
                                else -> {
                                    uploadStagedAudioClip(triggerTurn = false)
                                    SurfaceOutcomeWire("applied", "uploading to CAS")
                                }
                            }
                        }
                        else -> SurfaceOutcomeWire("rejected", "unknown record op")
                    }
                }
            }
            else -> SurfaceOutcomeWire("rejected", "unsupported command '$kind'")
        }

        val freshState = buildSurfaceStateWire()
        return SurfaceCommandReplyWire(outcome = outcome, state = freshState)
    }

    private fun playCasAudioClip(ref: MobileAudioRef) {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) {
            Toast.makeText(this, "Connect to a server first", Toast.LENGTH_SHORT).show()
            return
        }
        loadingAudioHash = ref.hash
        lifecycleScope.launch {
            try {
                val bytes = withContext(Dispatchers.IO) {
                    NativeBridge.fetchCasAudio(handle, ref.hash, ref.label)
                }
                when (val frame = AudioFrameParser.parse(bytes)) {
                    is AudioFrame.PlayPcm -> {
                        speechPlayer.stopImmediately()
                        audioMonitorPlayer.enqueue(frame)
                    }
                    is AudioFrame.Error -> {
                        Toast.makeText(
                            this@MainActivity,
                            "Audio failed: ${frame.message}",
                            Toast.LENGTH_SHORT,
                        ).show()
                    }
                    AudioFrame.Flush -> audioMonitorPlayer.flush()
                }
            } finally {
                if (loadingAudioHash == ref.hash) {
                    loadingAudioHash = null
                }
            }
        }
    }

    private fun loadRouteNudge(prefs: android.content.SharedPreferences, route: String): Long {
        return prefs.getLong("av_nudge_$route", 0L).coerceIn(-120L, 120L)
    }

    private fun pushAudioTelemetryToRust(
        metrics: dev.kaijutsu.android.speech.AudioHardwareMetrics,
        nudgeMs: Long,
    ) {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        lifecycleScope.launch(Dispatchers.IO) {
            NativeBridge.updateAudioTelemetry(
                handle = handle,
                route = metrics.route,
                measuredLatencyMs = metrics.measuredLatencyMs,
                latencySource = metrics.latencySource,
                manualNudgeMs = nudgeMs,
                displayHz = displayHzCached,
                underrunCount = metrics.underrunCount,
            )
        }
    }

    private suspend fun refreshBeatStateSuspend(handle: Long) {
        val raw = withContext(Dispatchers.IO) { NativeBridge.beatState(handle) }
        val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: return
        if (root["ok"]?.jsonPrimitive?.content == "true") {
            runCatching { json.decodeFromString<MobileBeatSnapshot>(root["data"].toString()) }
                .onSuccess { snap ->
                    beatSnapshot = snap
                    beatAnchoredMonoMs = SystemClock.elapsedRealtime()
                }
        }
    }

    private fun refreshStandTelemetry() {
        val handle = sessionHandle.get()
        if (handle == 0L || !NativeBridge.isLoaded) return
        val modeName = if (selectedTab == RootTab.Stand) "music_stand" else "chat"
        lifecycleScope.launch {
            val raw = withContext(Dispatchers.IO) {
                NativeBridge.standTelemetry(handle, deviceDisplayNameCached, modeName)
            }
            val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull() ?: return@launch
            if (root["ok"]?.jsonPrimitive?.content == "true") {
                runCatching { json.decodeFromString<MobileStandTelemetry>(root["data"].toString()) }
                    .onSuccess { standTelemetry = it }
            }
        }
    }

    private fun copyStandTelemetryToClipboard() {
        val handle = sessionHandle.get()
        val modeName = if (selectedTab == RootTab.Stand) "music_stand" else "chat"
        lifecycleScope.launch {
            val payload = if (handle != 0L && NativeBridge.isLoaded) {
                val raw = withContext(Dispatchers.IO) {
                    NativeBridge.standTelemetry(handle, deviceDisplayNameCached, modeName)
                }
                val root = runCatching { json.parseToJsonElement(raw).jsonObject }.getOrNull()
                if (root?.get("ok")?.jsonPrimitive?.content == "true") {
                    runCatching {
                        val parsed = json.decodeFromString<MobileStandTelemetry>(root["data"].toString())
                        standTelemetry = parsed
                        json.encodeToString(parsed)
                    }.getOrNull()
                } else {
                    null
                }
            } else {
                null
            } ?: json.encodeToString(standTelemetry ?: MobileStandTelemetry(device = deviceDisplayNameCached))
            val cm = getSystemService(CLIPBOARD_SERVICE) as ClipboardManager
            cm.setPrimaryClip(ClipData.newPlainText("Kaijutsu Stand Telemetry", payload))
            Toast.makeText(this@MainActivity, "Telemetry JSON copied", Toast.LENGTH_SHORT).show()
        }
    }

    companion object {
        private const val STATE_DRAFTS_BUNDLE = "drafts_by_context"
        private const val STATE_DRAFT_CTX_ID = "active_draft_ctx_id"
        private const val STATE_DRAFT_TEXT = "active_draft_text"
    }
}
