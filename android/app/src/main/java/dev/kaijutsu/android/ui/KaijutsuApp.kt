package dev.kaijutsu.android.ui

import android.graphics.Bitmap
import android.os.SystemClock
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Chat
import androidx.compose.material.icons.automirrored.filled.FactCheck
import androidx.compose.material.icons.filled.AccountTree
import androidx.compose.material.icons.filled.Headphones
import androidx.compose.material.icons.filled.HeadsetOff
import androidx.compose.material.icons.filled.MusicNote
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.foundation.layout.size
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.VerticalDivider
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.unit.dp
import dev.kaijutsu.android.core.AbcLayoutManifest
import dev.kaijutsu.android.core.ChatScrollAnchor
import dev.kaijutsu.android.core.DraftPhaseUi
import dev.kaijutsu.android.core.ImageAttachmentState
import dev.kaijutsu.android.core.MobileAskRow
import dev.kaijutsu.android.core.MobileAudioRef
import dev.kaijutsu.android.core.MobileBeatSnapshot
import dev.kaijutsu.android.core.MobileBlock
import dev.kaijutsu.android.core.MobileContextSummary
import dev.kaijutsu.android.core.MobileStandTelemetry
import dev.kaijutsu.android.core.MobileVisual
import dev.kaijutsu.android.core.RotatedSuccessor
import dev.kaijutsu.android.core.SavedServer
import dev.kaijutsu.android.core.StandBrightnessMode
import dev.kaijutsu.android.core.StandDisplayCapabilities
import dev.kaijutsu.android.core.StandLiveSnapshot
import dev.kaijutsu.android.core.StandReadingMode
import dev.kaijutsu.android.core.StandReadingState
import dev.kaijutsu.android.core.TailscaleStatus
import dev.kaijutsu.android.midi.MidiMonitorState
import dev.kaijutsu.android.speech.AudioHardwareMetrics
import dev.kaijutsu.android.speech.ClipCaptureState
import dev.kaijutsu.android.speech.PlaybackProgress

enum class RootTab { Chat, Stand, Contexts, Ledger }

/**
 * Adaptive Material 3 root shell:
 * - Compact (phones): 3-tab bottom [NavigationBar].
 * - Expanded (tablets landscape / ambient display, >= 840dp): left [NavigationRail]
 *   plus side-by-side Contexts + Chat panes when on the Chat view.
 * - Single Back in Chat view enters full-screen reading mode (hiding bars,
 *   header, and composer; tap top or bottom edge strip to restore).
 * - Double Back within 2s exits the app.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun KaijutsuApp(
    selectedTab: RootTab,
    onSelectTab: (RootTab) -> Unit,
    showPairingSheet: Boolean,
    onShowPairingSheetChange: (Boolean) -> Unit,
    deviceDisplayName: String,
    tailscaleStatus: TailscaleStatus,
    savedServers: List<SavedServer>,
    prefillServer: SavedServer?,
    prefillVersion: Long,
    contextLabel: String,
    activeContextId: String?,
    connectionSummary: String,
    isOffline: Boolean = false,
    deviceIdentity: String?,
    turnInFlight: Boolean,
    blocks: List<MobileBlock>,
    chatScrollAnchor: ChatScrollAnchor? = null,
    onSaveChatScrollAnchor: (String, ChatScrollAnchor) -> Unit = { _, _ -> },
    standReadingState: StandReadingState = StandReadingState(),
    onSaveStandReadingState: (String, StandReadingState) -> Unit = { _, _ -> },
    contexts: List<MobileContextSummary>,
    asks: List<MobileAskRow>,
    draftText: String,
    partialText: String,
    draftPhase: DraftPhaseUi,
    clipState: ClipCaptureState = ClipCaptureState.Idle,
    clipDestinationLabel: String = "",
    clipPreviewProgress: PlaybackProgress? = null,
    clipMediaVolumeWarning: String? = null,
    midiState: MidiMonitorState = MidiMonitorState(),
    imageState: ImageAttachmentState = ImageAttachmentState(),
    detectedRotation: RotatedSuccessor? = null,
    speakerEnabled: Boolean,
    isSpeaking: Boolean,
    audioMonitorEnabled: Boolean = false,
    isAudioPlaying: Boolean = false,
    loadingAudioHash: String? = null,
    beatSnapshot: MobileBeatSnapshot = MobileBeatSnapshot(),
    beatAnchoredMonoMs: Long = 0L,
    hardwareMetrics: AudioHardwareMetrics = AudioHardwareMetrics(),
    displayHz: Int = 60,
    manualNudgeMs: Long = 0L,
    standTelemetry: MobileStandTelemetry? = null,
    standPinnedChartKey: String? = null,
    staffScalePct: Int = 105,
    standReadingMode: StandReadingMode = StandReadingMode.Color,
    standBrightnessMode: StandBrightnessMode = StandBrightnessMode.Auto,
    standDisplayCapabilities: StandDisplayCapabilities = StandDisplayCapabilities(),
    remoteMicArmed: Boolean = false,
    onRemoteMicArmedChange: (Boolean) -> Unit = {},
    surfaceCueText: String? = null,
    onDismissSurfaceCue: () -> Unit = {},
    remotePageSignal: Pair<Long, String>? = null,
    remoteVoiceSignal: Pair<Long, String?>? = null,
    remotePinSignal: Pair<Long, Boolean>? = null,
    remoteChartSignal: Pair<Long, String?>? = null,
    onStandLiveSnapshot: (StandLiveSnapshot) -> Unit = {},
    pedalNextSignal: Long = 0L,
    pedalPrevSignal: Long = 0L,
    publicKeyOpenssh: String?,
    fingerprint: String?,
    unifiedPushEndpoint: String?,
    initialHost: String,
    initialPort: String,
    initialUsername: String,
    initialPinnedFingerprint: String?,
    onToggleBlockFold: (String) -> Unit,
    onDraftTextChange: (String) -> Unit,
    onStartListening: () -> Unit,
    onFinishListening: () -> Unit,
    onStartClipRecording: () -> Unit = {},
    onStopClipRecording: () -> Unit = {},
    onToggleClipPreview: () -> Unit = {},
    onToggleClipAutoLevel: () -> Unit = {},
    onDiscardClip: () -> Unit = {},
    onSaveClipOnly: () -> Unit = {},
    onSendClip: () -> Unit = {},
    onCaptureMidiWindow: (Int) -> Unit = {},
    onDiscardMidiClip: () -> Unit = {},
    onSaveMidiClipOnly: () -> Unit = {},
    onSendMidiClip: () -> Unit = {},
    onPickImage: () -> Unit = {},
    onDiscardImage: () -> Unit = {},
    onSaveImageOnly: () -> Unit = {},
    onSendImage: () -> Unit = {},
    onDiscardDraft: () -> Unit,
    onSendDraft: () -> Unit,
    onReconcilePending: (String) -> Unit,
    onConfirmRotatedSuccessor: () -> Unit,
    onFollowRotatedSuccessor: () -> Unit = {},
    onDismissRotatedNotice: () -> Unit = {},
    onToggleSpeaker: () -> Unit,
    onStopSpeaking: () -> Unit,
    onToggleAudioMonitor: () -> Unit = {},
    onPlayAudioClip: (MobileAudioRef) -> Unit = {},
    onLoadVisualBitmap: suspend (MobileVisual, Int) -> Result<Bitmap> = { _, _ ->
        Result.failure(IllegalStateException("media loader unavailable"))
    },
    onMeasureAbcSystems: suspend (String, Int, Int, String?) -> Result<AbcLayoutManifest> = { _, _, _, _ ->
        Result.failure(IllegalStateException("measure unavailable"))
    },
    onLoadAbcSystemBitmap: suspend (String, Int, Int, Int, String?) -> Result<Bitmap> = { _, _, _, _, _ ->
        Result.failure(IllegalStateException("system render unavailable"))
    },
    onOpenChartInStand: (String) -> Unit = {},
    onStaffScaleChange: (Int) -> Unit = {},
    onStandReadingModeChange: (StandReadingMode) -> Unit = {},
    onStandBrightnessModeChange: (StandBrightnessMode) -> Unit = {},
    onManualNudgeChange: (Long) -> Unit = {},
    onCopyTelemetry: () -> Unit = {},
    onRefreshTelemetry: () -> Unit = {},
    onStandDraftInputActiveChange: (Boolean) -> Unit = {},
    onInterruptModelTurn: () -> Unit,
    onSelectContext: (MobileContextSummary) -> Unit,
    onRefreshContexts: () -> Unit,
    onAllowAskOnce: (String) -> Unit,
    onDenyAsk: (String, String?) -> Unit,
    onJumpToContext: (String) -> Unit,
    onRefreshAsks: (Boolean) -> Unit,
    onGenerateKey: () -> Unit,
    onScanQr: () -> Unit,
    onRemoveSavedServer: (SavedServer) -> Unit,
    onConnect: (SavedServer) -> Unit,
    onExitApp: () -> Unit,
) {
    val context = LocalContext.current
    val density = LocalDensity.current
    val keyboardController = LocalSoftwareKeyboardController.current
    val focusManager = LocalFocusManager.current
    var immersiveReading by remember { mutableStateOf(false) }
    var manualComposeExpanded by remember { mutableStateOf(false) }
    var peekingTranscript by remember { mutableStateOf(false) }
    var lastBackPressMs by remember { mutableLongStateOf(0L) }
    val answerableCount = remember(asks) { asks.count { it.isOpen && it.offer.review } }
    val imeVisible = WindowInsets.ime.getBottom(density) > 0
    val composeFullscreen = selectedTab == RootTab.Chat &&
        !immersiveReading &&
        !showPairingSheet &&
        (manualComposeExpanded || (imeVisible && !peekingTranscript))

    LaunchedEffect(imeVisible) {
        if (!imeVisible) {
            peekingTranscript = false
        }
    }

    LaunchedEffect(selectedTab, showPairingSheet) {
        if (selectedTab != RootTab.Chat || showPairingSheet) {
            immersiveReading = false
            manualComposeExpanded = false
            peekingTranscript = false
        }
    }

    BackHandler(enabled = !showPairingSheet) {
        if (composeFullscreen) {
            if (draftPhase is DraftPhaseUi.Listening || draftPhase is DraftPhaseUi.Transcribing) {
                onFinishListening()
            }
            keyboardController?.hide()
            focusManager.clearFocus()
            manualComposeExpanded = false
            peekingTranscript = true
            lastBackPressMs = 0L
        } else if (selectedTab == RootTab.Stand) {
            onSelectTab(RootTab.Chat)
            lastBackPressMs = 0L
        } else if (selectedTab == RootTab.Chat && !immersiveReading) {
            // Close mic cleanly before hiding composer so mic is never open invisibly.
            if (draftPhase is DraftPhaseUi.Listening || draftPhase is DraftPhaseUi.Transcribing) {
                onFinishListening()
            }
            if (clipState is ClipCaptureState.Recording) {
                onStopClipRecording()
            }
            immersiveReading = true
            lastBackPressMs = 0L
        } else {
            val now = SystemClock.elapsedRealtime()
            if (now - lastBackPressMs <= 2000L) {
                onExitApp()
            } else {
                lastBackPressMs = now
                Toast.makeText(context, "Press back again to exit", Toast.LENGTH_SHORT).show()
            }
        }
    }

    BoxWithConstraints(modifier = Modifier.fillMaxSize()) {
        val isExpandedTablet = maxWidth >= 840.dp
        val useRail = maxWidth >= 600.dp
        val inStandMode = selectedTab == RootTab.Stand
        val hideChrome = inStandMode || composeFullscreen || (immersiveReading && selectedTab == RootTab.Chat)

        Scaffold(
            topBar = {
                if (!hideChrome) {
                    TopAppBar(
                        title = { Text("Kaijutsu") },
                        actions = {
                            FilterChip(
                                selected = audioMonitorEnabled,
                                onClick = onToggleAudioMonitor,
                                label = {
                                    Text(
                                        text = when {
                                            isAudioPlaying -> "Audio · live"
                                            audioMonitorEnabled -> "Audio: on"
                                            else -> "Audio: off"
                                        },
                                        maxLines = 1,
                                        softWrap = false,
                                    )
                                },
                                leadingIcon = {
                                    Icon(
                                        imageVector = if (audioMonitorEnabled || isAudioPlaying) {
                                            Icons.Default.Headphones
                                        } else {
                                            Icons.Default.HeadsetOff
                                        },
                                        contentDescription = null,
                                        modifier = Modifier.size(18.dp),
                                    )
                                },
                                modifier = Modifier.padding(end = 4.dp),
                            )
                            IconButton(onClick = { onShowPairingSheetChange(true) }) {
                                Icon(Icons.Default.Settings, contentDescription = "Pairing and connection")
                            }
                        },
                    )
                }
            },
            bottomBar = {
                if (!useRail && !hideChrome) {
                    NavigationBar {
                        NavigationBarItem(
                            selected = selectedTab == RootTab.Chat,
                            onClick = { onSelectTab(RootTab.Chat) },
                            icon = { Icon(Icons.AutoMirrored.Filled.Chat, contentDescription = null) },
                            label = { Text("Chat") },
                        )
                        NavigationBarItem(
                            selected = selectedTab == RootTab.Stand,
                            onClick = { onSelectTab(RootTab.Stand) },
                            icon = { Icon(Icons.Default.MusicNote, contentDescription = null) },
                            label = { Text("Stand") },
                        )
                        NavigationBarItem(
                            selected = selectedTab == RootTab.Contexts,
                            onClick = { onSelectTab(RootTab.Contexts) },
                            icon = { Icon(Icons.Default.AccountTree, contentDescription = null) },
                            label = { Text("Contexts") },
                        )
                        NavigationBarItem(
                            selected = selectedTab == RootTab.Ledger,
                            onClick = { onSelectTab(RootTab.Ledger) },
                            icon = { LedgerBadgeIcon(answerableCount) },
                            label = { Text("Ledger") },
                        )
                    }
                }
            },
        ) { innerPadding ->
            Row(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(innerPadding)
                    .consumeWindowInsets(innerPadding)
                    .imePadding(),
            ) {
                if (useRail && !hideChrome) {
                    NavigationRail {
                        NavigationRailItem(
                            selected = selectedTab == RootTab.Chat,
                            onClick = { onSelectTab(RootTab.Chat) },
                            icon = { Icon(Icons.AutoMirrored.Filled.Chat, contentDescription = null) },
                            label = { Text("Chat") },
                        )
                        NavigationRailItem(
                            selected = selectedTab == RootTab.Stand,
                            onClick = { onSelectTab(RootTab.Stand) },
                            icon = { Icon(Icons.Default.MusicNote, contentDescription = null) },
                            label = { Text("Stand") },
                        )
                        NavigationRailItem(
                            selected = selectedTab == RootTab.Contexts,
                            onClick = { onSelectTab(RootTab.Contexts) },
                            icon = { Icon(Icons.Default.AccountTree, contentDescription = null) },
                            label = { Text("Contexts") },
                        )
                        NavigationRailItem(
                            selected = selectedTab == RootTab.Ledger,
                            onClick = { onSelectTab(RootTab.Ledger) },
                            icon = { LedgerBadgeIcon(answerableCount) },
                            label = { Text("Ledger") },
                        )
                    }
                    VerticalDivider()
                }

                when {
                    selectedTab == RootTab.Stand -> StandScreen(
                        contextId = activeContextId,
                        contextLabel = contextLabel,
                        connectionSummary = connectionSummary,
                        isOffline = isOffline,
                        turnInFlight = turnInFlight,
                        blocks = blocks,
                        asks = asks,
                        draftText = draftText,
                        partialText = partialText,
                        draftPhase = draftPhase,
                        clipState = clipState,
                        clipDestinationLabel = clipDestinationLabel,
                        clipPreviewProgress = clipPreviewProgress,
                        clipMediaVolumeWarning = clipMediaVolumeWarning,
                        midiState = midiState,
                        speakerEnabled = speakerEnabled,
                        audioMonitorEnabled = audioMonitorEnabled,
                        isSpeaking = isSpeaking,
                        isAudioPlaying = isAudioPlaying,
                        loadingAudioHash = loadingAudioHash,
                        beatSnapshot = beatSnapshot,
                        beatAnchoredMonoMs = beatAnchoredMonoMs,
                        hardwareMetrics = hardwareMetrics,
                        displayHz = displayHz,
                        manualNudgeMs = manualNudgeMs,
                        standTelemetry = standTelemetry,
                        initialPinnedKey = standPinnedChartKey,
                        initialStandState = standReadingState,
                        onStandStateChange = onSaveStandReadingState,
                        staffScalePct = staffScalePct,
                        standReadingMode = standReadingMode,
                        standBrightnessMode = standBrightnessMode,
                        standDisplayCapabilities = standDisplayCapabilities,
                        remoteMicArmed = remoteMicArmed,
                        onRemoteMicArmedChange = onRemoteMicArmedChange,
                        surfaceCueText = surfaceCueText,
                        onDismissSurfaceCue = onDismissSurfaceCue,
                        remotePageSignal = remotePageSignal,
                        remoteVoiceSignal = remoteVoiceSignal,
                        remotePinSignal = remotePinSignal,
                        remoteChartSignal = remoteChartSignal,
                        onStandLiveSnapshot = onStandLiveSnapshot,
                        pedalNextSignal = pedalNextSignal,
                        pedalPrevSignal = pedalPrevSignal,
                        onStaffScaleChange = onStaffScaleChange,
                        onStandReadingModeChange = onStandReadingModeChange,
                        onStandBrightnessModeChange = onStandBrightnessModeChange,
                        onManualNudgeChange = onManualNudgeChange,
                        onCopyTelemetry = onCopyTelemetry,
                        onRefreshTelemetry = onRefreshTelemetry,
                        onExitStand = { onSelectTab(RootTab.Chat) },
                        onOpenContexts = { onSelectTab(RootTab.Contexts) },
                        onDraftTextChange = onDraftTextChange,
                        onStartListening = onStartListening,
                        onFinishListening = onFinishListening,
                        onStartClipRecording = onStartClipRecording,
                        onStopClipRecording = onStopClipRecording,
                        onToggleClipPreview = onToggleClipPreview,
                        onToggleClipAutoLevel = onToggleClipAutoLevel,
                        onDiscardClip = onDiscardClip,
                        onSaveClipOnly = onSaveClipOnly,
                        onSendClip = onSendClip,
                        onCaptureMidiWindow = onCaptureMidiWindow,
                        onDiscardMidiClip = onDiscardMidiClip,
                        onSaveMidiClipOnly = onSaveMidiClipOnly,
                        onSendMidiClip = onSendMidiClip,
                        onDiscardDraft = onDiscardDraft,
                        onSendDraft = onSendDraft,
                        onToggleSpeaker = onToggleSpeaker,
                        onToggleAudioMonitor = onToggleAudioMonitor,
                        onStopAllAudio = onStopSpeaking,
                        onInterruptModelTurn = onInterruptModelTurn,
                        onPlayAudioClip = onPlayAudioClip,
                        onAllowAskOnce = onAllowAskOnce,
                        onDenyAsk = onDenyAsk,
                        onMeasureAbcSystems = onMeasureAbcSystems,
                        onLoadAbcSystemBitmap = onLoadAbcSystemBitmap,
                        onLoadVisualBitmap = onLoadVisualBitmap,
                        onDraftInputActiveChange = onStandDraftInputActiveChange,
                        modifier = Modifier.weight(1f),
                    )
                    isExpandedTablet && selectedTab == RootTab.Chat && !hideChrome -> {
                        ContextsScreen(
                            contexts = contexts,
                            activeContextId = activeContextId,
                            onSelectContext = onSelectContext,
                            onRefresh = onRefreshContexts,
                            modifier = Modifier
                                .width(320.dp)
                                .fillMaxHeight(),
                        )
                        VerticalDivider()
                        ChatScreen(
                            contextId = activeContextId,
                            contextLabel = contextLabel,
                            connectionSummary = connectionSummary,
                            deviceIdentity = deviceIdentity,
                            turnInFlight = turnInFlight,
                            blocks = blocks,
                            initialScrollAnchor = chatScrollAnchor,
                            onSaveScrollAnchor = onSaveChatScrollAnchor,
                            draftText = draftText,
                            partialText = partialText,
                            draftPhase = draftPhase,
                            clipState = clipState,
                            clipDestinationLabel = clipDestinationLabel,
                            clipPreviewProgress = clipPreviewProgress,
                            clipMediaVolumeWarning = clipMediaVolumeWarning,
                            midiState = midiState,
                            detectedRotation = detectedRotation,
                            speakerEnabled = speakerEnabled,
                            isSpeaking = isSpeaking || isAudioPlaying,
                            loadingAudioHash = loadingAudioHash,
                            showContextSwitcher = false,
                            immersiveReading = false,
                            composeFullscreen = composeFullscreen,
                            onRequestExpandCompose = {
                                peekingTranscript = false
                                manualComposeExpanded = true
                            },
                            onExitComposeToRead = {
                                manualComposeExpanded = false
                                peekingTranscript = true
                            },
                            onExitImmersive = { immersiveReading = false },
                            onOpenContextSwitcher = { onSelectTab(RootTab.Contexts) },
                            onToggleBlockFold = onToggleBlockFold,
                            onDraftTextChange = onDraftTextChange,
                            onStartListening = onStartListening,
                            onFinishListening = onFinishListening,
                            onStartClipRecording = onStartClipRecording,
                            onStopClipRecording = onStopClipRecording,
                            onToggleClipPreview = onToggleClipPreview,
                            onToggleClipAutoLevel = onToggleClipAutoLevel,
                            onDiscardClip = onDiscardClip,
                            onSaveClipOnly = onSaveClipOnly,
                            onSendClip = onSendClip,
                            onCaptureMidiWindow = onCaptureMidiWindow,
                            onDiscardMidiClip = onDiscardMidiClip,
                            onSaveMidiClipOnly = onSaveMidiClipOnly,
                            onSendMidiClip = onSendMidiClip,
                            onPickImage = onPickImage,
                            onDiscardImage = onDiscardImage,
                            onSaveImageOnly = onSaveImageOnly,
                            onSendImage = onSendImage,
                            onDiscardDraft = onDiscardDraft,
                            onSendDraft = onSendDraft,
                            onReconcilePending = onReconcilePending,
                            onConfirmRotatedSuccessor = onConfirmRotatedSuccessor,
                            onFollowRotatedSuccessor = onFollowRotatedSuccessor,
                            onDismissRotatedNotice = onDismissRotatedNotice,
                            onToggleSpeaker = onToggleSpeaker,
                            onStopSpeaking = onStopSpeaking,
                            onPlayAudioClip = onPlayAudioClip,
                            onLoadVisualBitmap = onLoadVisualBitmap,
                            onOpenChartInStand = onOpenChartInStand,
                            onInterruptModelTurn = onInterruptModelTurn,
                            modifier = Modifier
                                .weight(1f)
                                .fillMaxHeight(),
                        )
                    }
                    selectedTab == RootTab.Chat -> ChatScreen(
                        contextId = activeContextId,
                        contextLabel = contextLabel,
                        connectionSummary = connectionSummary,
                        deviceIdentity = deviceIdentity,
                        turnInFlight = turnInFlight,
                        blocks = blocks,
                        initialScrollAnchor = chatScrollAnchor,
                        onSaveScrollAnchor = onSaveChatScrollAnchor,
                        draftText = draftText,
                        partialText = partialText,
                        draftPhase = draftPhase,
                        clipState = clipState,
                        clipDestinationLabel = clipDestinationLabel,
                        clipPreviewProgress = clipPreviewProgress,
                        clipMediaVolumeWarning = clipMediaVolumeWarning,
                        midiState = midiState,
                        imageState = imageState,
                        detectedRotation = detectedRotation,
                        speakerEnabled = speakerEnabled,
                        isSpeaking = isSpeaking || isAudioPlaying,
                        loadingAudioHash = loadingAudioHash,
                        showContextSwitcher = !isExpandedTablet,
                        immersiveReading = immersiveReading && selectedTab == RootTab.Chat,
                        composeFullscreen = composeFullscreen,
                        onRequestExpandCompose = {
                            peekingTranscript = false
                            manualComposeExpanded = true
                        },
                        onExitComposeToRead = {
                            manualComposeExpanded = false
                            peekingTranscript = true
                        },
                        onExitImmersive = { immersiveReading = false },
                        onOpenContextSwitcher = { onSelectTab(RootTab.Contexts) },
                        onToggleBlockFold = onToggleBlockFold,
                        onDraftTextChange = onDraftTextChange,
                        onStartListening = onStartListening,
                        onFinishListening = onFinishListening,
                        onStartClipRecording = onStartClipRecording,
                        onStopClipRecording = onStopClipRecording,
                        onToggleClipPreview = onToggleClipPreview,
                        onToggleClipAutoLevel = onToggleClipAutoLevel,
                        onDiscardClip = onDiscardClip,
                        onSaveClipOnly = onSaveClipOnly,
                        onSendClip = onSendClip,
                        onCaptureMidiWindow = onCaptureMidiWindow,
                        onDiscardMidiClip = onDiscardMidiClip,
                        onSaveMidiClipOnly = onSaveMidiClipOnly,
                        onSendMidiClip = onSendMidiClip,
                        onPickImage = onPickImage,
                        onDiscardImage = onDiscardImage,
                        onSaveImageOnly = onSaveImageOnly,
                        onSendImage = onSendImage,
                        onDiscardDraft = onDiscardDraft,
                        onSendDraft = onSendDraft,
                        onReconcilePending = onReconcilePending,
                        onConfirmRotatedSuccessor = onConfirmRotatedSuccessor,
                        onFollowRotatedSuccessor = onFollowRotatedSuccessor,
                        onDismissRotatedNotice = onDismissRotatedNotice,
                        onToggleSpeaker = onToggleSpeaker,
                        onStopSpeaking = onStopSpeaking,
                        onPlayAudioClip = onPlayAudioClip,
                        onLoadVisualBitmap = onLoadVisualBitmap,
                        onOpenChartInStand = onOpenChartInStand,
                        onInterruptModelTurn = onInterruptModelTurn,
                        modifier = Modifier.weight(1f),
                    )
                    selectedTab == RootTab.Contexts -> ContextsScreen(
                        contexts = contexts,
                        activeContextId = activeContextId,
                        onSelectContext = onSelectContext,
                        onRefresh = onRefreshContexts,
                        modifier = Modifier.weight(1f),
                    )
                    selectedTab == RootTab.Ledger -> LedgerScreen(
                        asks = asks,
                        onAllowOnce = onAllowAskOnce,
                        onDeny = onDenyAsk,
                        onJumpToContext = onJumpToContext,
                        onRefresh = onRefreshAsks,
                        modifier = Modifier.weight(1f),
                    )
                }
            }
        }
    }

    if (showPairingSheet) {
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { onShowPairingSheetChange(false) },
            sheetState = sheetState,
        ) {
            PairingSheet(
                deviceDisplayName = deviceDisplayName,
                tailscaleStatus = tailscaleStatus,
                savedServers = savedServers,
                prefillServer = prefillServer,
                prefillVersion = prefillVersion,
                initialHost = initialHost,
                initialPort = initialPort,
                initialUsername = initialUsername,
                initialPinnedFingerprint = initialPinnedFingerprint,
                publicKeyOpenssh = publicKeyOpenssh,
                fingerprint = fingerprint,
                unifiedPushEndpoint = unifiedPushEndpoint,
                onGenerateKey = onGenerateKey,
                onScanQr = onScanQr,
                onRemoveSavedServer = onRemoveSavedServer,
                onConnect = { server ->
                    onConnect(server)
                    onShowPairingSheetChange(false)
                },
            )
        }
    }
}

@Composable
private fun LedgerBadgeIcon(answerableCount: Int) {
    BadgedBox(
        badge = {
            if (answerableCount > 0) {
                Badge { Text(answerableCount.toString()) }
            }
        },
    ) {
        Icon(Icons.AutoMirrored.Filled.FactCheck, contentDescription = null)
    }
}
