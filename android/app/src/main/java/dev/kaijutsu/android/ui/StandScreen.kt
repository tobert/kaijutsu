package dev.kaijutsu.android.ui

import android.app.Activity
import android.graphics.Bitmap
import android.os.SystemClock
import android.view.WindowManager
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Chat
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.automirrored.filled.VolumeOff
import androidx.compose.material.icons.automirrored.filled.VolumeUp
import androidx.compose.material.icons.filled.AutoStories
import androidx.compose.material.icons.filled.Brightness6
import androidx.compose.material.icons.filled.ChevronLeft
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.CloudOff
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.FiberManualRecord
import androidx.compose.material.icons.filled.Headphones
import androidx.compose.material.icons.filled.HeadsetOff
import androidx.compose.material.icons.filled.Keyboard
import androidx.compose.material.icons.filled.Mic
import androidx.compose.material.icons.filled.MusicNote
import androidx.compose.material.icons.filled.Piano
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.PushPin
import androidx.compose.material.icons.filled.Stop
import androidx.compose.material.icons.filled.Visibility
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ElevatedCard
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedIconButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.VerticalDivider
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableDoubleStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameMillis
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.LifecycleOwner
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.tooling.preview.Preview
import androidx.compose.ui.unit.dp
import dev.kaijutsu.android.core.AbcLayoutManifest
import dev.kaijutsu.android.core.DraftPhaseUi
import dev.kaijutsu.android.core.MobileAskRow
import dev.kaijutsu.android.core.MobileAudioRef
import dev.kaijutsu.android.core.MobileBeatSnapshot
import dev.kaijutsu.android.core.MobileBlock
import dev.kaijutsu.android.core.MobileStandTelemetry
import dev.kaijutsu.android.core.MobileVisual
import dev.kaijutsu.android.core.ReadingPositionMath
import dev.kaijutsu.android.core.StandBrightnessMode
import dev.kaijutsu.android.core.StandChartItem
import dev.kaijutsu.android.core.StandDisplayCapabilities
import dev.kaijutsu.android.core.StandDisplayController
import dev.kaijutsu.android.core.StandDisplayPolicy
import dev.kaijutsu.android.core.StandLiveSnapshot
import dev.kaijutsu.android.core.StandReadingMode
import dev.kaijutsu.android.core.StandReadingState
import dev.kaijutsu.android.core.StandState
import dev.kaijutsu.android.midi.MidiMonitorState
import dev.kaijutsu.android.speech.AudioHardwareMetrics
import dev.kaijutsu.android.speech.ClipCaptureState
import dev.kaijutsu.android.speech.PlaybackProgress
import kotlin.math.floor
import kotlin.math.roundToInt

enum class StandSubMode { Music, Watch }

private val StandPaperBg = Color(0xFFFAF8F4)
private val StandPaperBar = Color(0xFFEFECE5)
private val StandInk = Color(0xFF1A1A1A)

/**
 * Tablet-first Music Stand Mode (and secondary Agent Watch companion).
 *
 * Layout is bottom-decked so the physical music stand ledge and Android nav bar
 * sit under the control deck while sheet music fills the top eye-level canvas.
 * Supports 1-tap page turns, Bluetooth HID page-turner pedals (`pedalTurnVersion`),
 * Follow vs Pin non-yanking chart updates, live A/V-compensated BeatSync, and
 * a default-open tablet landscape live jam feed.
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun StandScreen(
    contextId: String? = null,
    contextLabel: String,
    connectionSummary: String,
    isOffline: Boolean = false,
    turnInFlight: Boolean,
    blocks: List<MobileBlock>,
    asks: List<MobileAskRow>,
    draftText: String,
    partialText: String,
    draftPhase: DraftPhaseUi,
    clipState: ClipCaptureState = ClipCaptureState.Idle,
    clipDestinationLabel: String = "",
    clipPreviewProgress: PlaybackProgress? = null,
    clipMediaVolumeWarning: String? = null,
    midiState: MidiMonitorState = MidiMonitorState(),
    speakerEnabled: Boolean,
    audioMonitorEnabled: Boolean,
    isSpeaking: Boolean,
    isAudioPlaying: Boolean,
    loadingAudioHash: String?,
    beatSnapshot: MobileBeatSnapshot,
    beatAnchoredMonoMs: Long,
    hardwareMetrics: AudioHardwareMetrics,
    displayHz: Int,
    manualNudgeMs: Long,
    standTelemetry: MobileStandTelemetry?,
    initialSubMode: StandSubMode = StandSubMode.Music,
    initialPinnedKey: String? = null,
    initialStandState: StandReadingState = StandReadingState(),
    onStandStateChange: (String, StandReadingState) -> Unit = { _, _ -> },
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
    onStaffScaleChange: (Int) -> Unit = {},
    onStandReadingModeChange: (StandReadingMode) -> Unit = {},
    onStandBrightnessModeChange: (StandBrightnessMode) -> Unit = {},
    onManualNudgeChange: (Long) -> Unit = {},
    onCopyTelemetry: () -> Unit = {},
    onRefreshTelemetry: () -> Unit = {},
    onExitStand: () -> Unit,
    onOpenContexts: () -> Unit,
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
    onDiscardDraft: () -> Unit,
    onSendDraft: () -> Unit,
    onToggleSpeaker: () -> Unit,
    onToggleAudioMonitor: () -> Unit,
    onStopAllAudio: () -> Unit,
    onInterruptModelTurn: () -> Unit,
    onPlayAudioClip: (MobileAudioRef) -> Unit,
    onAllowAskOnce: (String) -> Unit,
    onDenyAsk: (String, String?) -> Unit,
    onMeasureAbcSystems: suspend (String, Int, Int, String?) -> Result<AbcLayoutManifest>,
    onLoadAbcSystemBitmap: suspend (String, Int, Int, Int, String?) -> Result<Bitmap>,
    onLoadVisualBitmap: suspend (MobileVisual, Int) -> Result<Bitmap>,
    onDraftInputActiveChange: (Boolean) -> Unit = {},
    modifier: Modifier = Modifier,
) {
    val ctx = LocalContext.current
    val latestReadingMode by rememberUpdatedState(standReadingMode)
    val latestBrightnessMode by rememberUpdatedState(standBrightnessMode)
    // Keep the screen awake, apply optional brightness override, and manage
    // Lenovo ZUI Reading Mode ONLY while Stand Mode is active in the foreground.
    DisposableEffect(ctx) {
        val activity = ctx as? Activity
        val window = activity?.window
        window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        val readingBaseline = StandDisplayController.captureReadingMode(ctx)
        StandDisplayController.applyWindowBrightness(activity, latestBrightnessMode)
        StandDisplayController.applyReadingMode(ctx, latestReadingMode, readingBaseline)

        val lifecycleOwner = ctx as? LifecycleOwner
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> {
                    StandDisplayController.applyWindowBrightness(activity, latestBrightnessMode)
                    StandDisplayController.applyReadingMode(ctx, latestReadingMode, readingBaseline)
                }
                Lifecycle.Event.ON_PAUSE -> {
                    StandDisplayController.restoreReadingMode(ctx, readingBaseline)
                }
                else -> {}
            }
        }
        lifecycleOwner?.lifecycle?.addObserver(observer)

        onDispose {
            lifecycleOwner?.lifecycle?.removeObserver(observer)
            window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            StandDisplayController.clearWindowBrightness(activity)
            StandDisplayController.restoreReadingMode(ctx, readingBaseline)
            // Safety invariant: leaving Stand Mode always disarms remote mic immediately.
            onRemoteMicArmedChange(false)
        }
    }
    LaunchedEffect(standBrightnessMode) {
        StandDisplayController.applyWindowBrightness(ctx as? Activity, standBrightnessMode)
    }
    LaunchedEffect(standReadingMode) {
        val baseline = StandDisplayController.captureReadingMode(ctx)?.let { current ->
            if (standReadingMode == StandReadingMode.Off) current.copy(switchOn = 0) else current
        }
        StandDisplayController.applyReadingMode(ctx, standReadingMode, baseline)
    }

    var subMode by remember(contextId) {
        mutableStateOf(
            if (initialStandState.subMode == "watch") StandSubMode.Watch else initialSubMode,
        )
    }
    var pinnedKey by remember(contextId, initialPinnedKey) {
        mutableStateOf(initialPinnedKey ?: initialStandState.pinnedChartKey)
    }
    var selectedVoiceId by remember(contextId) {
        mutableStateOf(initialStandState.selectedVoiceId)
    }
    var dismissedPendingKey by remember(contextId) { mutableStateOf<String?>(null) }
    // Default to 1-tap / Bluetooth-pedal Page Turn mode per Amy's stand ergonomics.
    var pageTurnMode by remember(contextId) { mutableStateOf(initialStandState.pageTurnMode) }
    var currentPage by remember(contextId) { mutableIntStateOf(initialStandState.currentPage.coerceAtLeast(0)) }
    var totalPages by remember(contextId) { mutableIntStateOf(1) }
    var lastActiveChartKey by remember(contextId) { mutableStateOf<String?>(null) }
    var showSyncSheet by remember { mutableStateOf(false) }
    var fullscreenVisual by remember { mutableStateOf<MobileVisual?>(null) }

    val charts = remember(blocks) { StandState.extractCharts(blocks) }
    val selection = remember(charts, pinnedKey, dismissedPendingKey) {
        StandState.resolveChartSelection(charts, pinnedKey, dismissedPendingKey)
    }

    // Preserve saved page across tab switches, backgrounding, and network blips;
    // reset to page 0 ONLY when switching from one resolved chart to a different one.
    val activeChartKey = selection.active?.key
    LaunchedEffect(activeChartKey) {
        val next = ReadingPositionMath.resolveStandPageOnChartChange(
            previousChartKey = lastActiveChartKey,
            nextChartKey = activeChartKey,
            currentPage = currentPage,
            totalPages = totalPages.coerceAtLeast(currentPage + 1),
        )
        currentPage = next
        if (activeChartKey != null) {
            lastActiveChartKey = activeChartKey
        }
    }

    // Persist Stand reading state (pinned chart, part/voice filter, page,
    // page-turn mode, sub-mode) so returning to Stand or reopening offline keeps
    // each stand locked to its exact trombone/instrument part and page.
    val latestSaveStandState by rememberUpdatedState(onStandStateChange)
    LaunchedEffect(contextId, pinnedKey, selectedVoiceId, currentPage, pageTurnMode, subMode) {
        val ctxId = contextId ?: return@LaunchedEffect
        latestSaveStandState(
            ctxId,
            StandReadingState(
                pinnedChartKey = pinnedKey,
                selectedVoiceId = selectedVoiceId,
                currentPage = currentPage,
                pageTurnMode = pageTurnMode,
                subMode = if (subMode == StandSubMode.Watch) "watch" else "music",
            ),
        )
    }

    // Bluetooth pedal hardware key signals.
    LaunchedEffect(pedalNextSignal) {
        if (pedalNextSignal > 0L && subMode == StandSubMode.Music && pageTurnMode) {
            currentPage = (currentPage + 1).coerceAtMost((totalPages - 1).coerceAtLeast(0))
        }
    }
    LaunchedEffect(pedalPrevSignal) {
        if (pedalPrevSignal > 0L && subMode == StandSubMode.Music && pageTurnMode) {
            currentPage = (currentPage - 1).coerceAtLeast(0)
        }
    }

    // Remote kaijutsu-surface directives (only active while StandScreen is composed).
    LaunchedEffect(remotePageSignal) {
        val action = remotePageSignal?.second ?: return@LaunchedEffect
        val maxPage = (totalPages - 1).coerceAtLeast(0)
        currentPage = when {
            action == "next" -> (currentPage + 1).coerceAtMost(maxPage)
            action == "prev" -> (currentPage - 1).coerceAtLeast(0)
            else -> ((action.toIntOrNull() ?: 1) - 1).coerceIn(0, maxPage)
        }
    }
    LaunchedEffect(remoteVoiceSignal) {
        val sig = remoteVoiceSignal ?: return@LaunchedEffect
        selectedVoiceId = sig.second?.takeIf { it.isNotBlank() }
        currentPage = 0
    }
    LaunchedEffect(remotePinSignal) {
        val sig = remotePinSignal ?: return@LaunchedEffect
        pinnedKey = if (sig.second) selection.active?.key else null
        dismissedPendingKey = null
    }
    LaunchedEffect(remoteChartSignal) {
        val sig = remoteChartSignal ?: return@LaunchedEffect
        val targetKey = sig.second
        if (targetKey.isNullOrBlank() || targetKey.equals("latest", ignoreCase = true)) {
            pinnedKey = null
        } else {
            pinnedKey = targetKey
        }
        dismissedPendingKey = null
        currentPage = 0
    }

    // Report live stand state upward for kaijutsu-surface telemetry.
    val latestReportLive by rememberUpdatedState(onStandLiveSnapshot)
    LaunchedEffect(
        subMode,
        selection.active?.key,
        selection.active?.visual?.displayTitle,
        selectedVoiceId,
        currentPage,
        totalPages,
        pinnedKey,
    ) {
        latestReportLive(
            StandLiveSnapshot(
                subMode = if (subMode == StandSubMode.Watch) "watch" else "music",
                activeChartKey = selection.active?.key,
                activeChartTitle = selection.active?.visual?.displayTitle,
                activePart = selectedVoiceId,
                currentPage = if (totalPages > 0) currentPage + 1 else 0,
                totalPages = totalPages,
                pinned = pinnedKey != null,
            ),
        )
    }

    // Smooth 60 fps A/V-compensated beat interpolation (single steady loop,
    // no cancellation/flicker when 1.5 s snapshots refresh).
    var visualBeat by remember { mutableDoubleStateOf(0.0) }
    val latestBeatSnap by rememberUpdatedState(beatSnapshot)
    val latestBeatAnchor by rememberUpdatedState(beatAnchoredMonoMs)
    val latestAudioLat by rememberUpdatedState(hardwareMetrics.measuredLatencyMs)
    val latestDisplayHz by rememberUpdatedState(displayHz)
    val latestManualNudge by rememberUpdatedState(manualNudgeMs)
    val latestMonitorOn by rememberUpdatedState(audioMonitorEnabled)

    LaunchedEffect(beatSnapshot.active) {
        if (!beatSnapshot.active) {
            visualBeat = 0.0
            return@LaunchedEffect
        }
        while (true) {
            withFrameMillis {
                val snap = latestBeatSnap
                if (snap.active && snap.tempoBps > 0.0) {
                    visualBeat = StandState.computeVisualBeat(
                        snap = snap,
                        anchoredAtMonoMs = latestBeatAnchor,
                        nowMonoMs = SystemClock.elapsedRealtime(),
                        audioLatencyMs = latestAudioLat,
                        displayHz = latestDisplayHz,
                        manualNudgeMs = latestManualNudge,
                        monitorEnabled = latestMonitorOn,
                    )
                }
            }
        }
    }

    LaunchedEffect(Unit) {
        onDraftInputActiveChange(false)
    }

    fullscreenVisual?.let { visual ->
        FullscreenMediaDialog(
            visual = visual,
            onLoadBitmap = onLoadVisualBitmap,
            onDismiss = { fullscreenVisual = null },
        )
    }

    BoxWithConstraints(
        modifier = modifier
            .fillMaxSize()
            .statusBarsPadding(),
    ) {
        val isWideTablet = maxWidth >= 840.dp
        val isLandscape = maxWidth > maxHeight
        var feedOpen by remember(isLandscape) {
            mutableStateOf(
                StandDisplayPolicy.defaultFeedOpen(
                    widthDp = maxWidth.value.toInt(),
                    heightDp = maxHeight.value.toInt(),
                ),
            )
        }

        Column(modifier = Modifier.fillMaxSize()) {
            // 0. OPTIONAL CONDUCTOR CUE BANNER (from `kj surface cue`, 1-tap dismissible)
            if (!surfaceCueText.isNullOrBlank()) {
                Surface(
                    color = MaterialTheme.colorScheme.primaryContainer,
                    tonalElevation = 4.dp,
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable { onDismissSurfaceCue() },
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(
                            text = surfaceCueText,
                            style = MaterialTheme.typography.titleMedium,
                            fontWeight = FontWeight.SemiBold,
                            color = MaterialTheme.colorScheme.onPrimaryContainer,
                            modifier = Modifier.weight(1f),
                        )
                        IconButton(
                            onClick = onDismissSurfaceCue,
                            modifier = Modifier.size(28.dp),
                        ) {
                            Icon(
                                Icons.Default.Close,
                                contentDescription = "Dismiss cue",
                                tint = MaterialTheme.colorScheme.onPrimaryContainer,
                                modifier = Modifier.size(18.dp),
                            )
                        }
                    }
                }
            }

            // 1. TOP EYE-LEVEL CANVAS (~82–86% of vertical pixels; zero top logo/app bar!)
            Row(
                modifier = Modifier
                    .weight(1f)
                    .fillMaxWidth(),
            ) {
                when (subMode) {
                    StandSubMode.Music -> {
                        MusicStandCanvas(
                            selection = selection,
                            pinnedKey = pinnedKey,
                            selectedVoiceId = selectedVoiceId,
                            staffScalePct = staffScalePct,
                            pageTurnMode = pageTurnMode,
                            currentPage = currentPage,
                            onPageCountChanged = { count ->
                                totalPages = count.coerceAtLeast(1)
                                if (currentPage >= totalPages) {
                                    currentPage = (totalPages - 1).coerceAtLeast(0)
                                }
                            },
                            onPageChange = { next ->
                                currentPage = next.coerceIn(0, (totalPages - 1).coerceAtLeast(0))
                            },
                            onSelectChart = { item ->
                                pinnedKey = item.key
                                dismissedPendingKey = null
                            },
                            onSelectVoice = { voiceId ->
                                selectedVoiceId = voiceId
                                currentPage = 0
                            },
                            onTogglePin = {
                                pinnedKey = if (pinnedKey != null) null else selection.active?.key
                                dismissedPendingKey = null
                            },
                            onFollowPending = { pending ->
                                pinnedKey = null
                                dismissedPendingKey = null
                                currentPage = 0
                            },
                            onDismissPending = { pending ->
                                dismissedPendingKey = pending.key
                            },
                            onScaleChange = onStaffScaleChange,
                            onTogglePageMode = { pageTurnMode = !pageTurnMode },
                            onMeasureAbcSystems = onMeasureAbcSystems,
                            onLoadAbcSystemBitmap = onLoadAbcSystemBitmap,
                            modifier = Modifier
                                .weight(1f)
                                .fillMaxHeight(),
                        )
                    }
                    StandSubMode.Watch -> {
                        AgentWatchCanvas(
                            contextLabel = contextLabel,
                            connectionSummary = connectionSummary,
                            turnInFlight = turnInFlight,
                            blocks = blocks,
                            asks = asks,
                            loadingAudioHash = loadingAudioHash,
                            isWide = isWideTablet,
                            onPlayAudioClip = onPlayAudioClip,
                            onAllowAskOnce = onAllowAskOnce,
                            onDenyAsk = onDenyAsk,
                            onLoadVisualBitmap = onLoadVisualBitmap,
                            onOpenFullscreenVisual = { fullscreenVisual = it },
                            modifier = Modifier
                                .weight(1f)
                                .fillMaxHeight(),
                        )
                    }
                }

                // Default-open live jam feed side drawer on wide tablets (1-tap collapsible).
                if (isWideTablet && feedOpen && subMode == StandSubMode.Music) {
                    VerticalDivider()
                    StandSideFeed(
                        blocks = blocks,
                        turnInFlight = turnInFlight,
                        loadingAudioHash = loadingAudioHash,
                        onPlayAudioClip = onPlayAudioClip,
                        onLoadVisualBitmap = onLoadVisualBitmap,
                        onOpenFullscreenVisual = { fullscreenVisual = it },
                        modifier = Modifier
                            .width(300.dp)
                            .fillMaxHeight(),
                    )
                }
            }

            // 1b. CONDITIONAL USB MIDI ROLLING-BUFFER STRIP (only when a MIDI clip is captured)
            if (midiState.stagedClip != null) {
                Box(modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp)) {
                    MidiClipStrip(
                        midiState = midiState,
                        destinationLabel = clipDestinationLabel.ifBlank { contextLabel },
                        hasCaption = draftText.isNotBlank(),
                        onResliceWindow = onCaptureMidiWindow,
                        onDiscard = onDiscardMidiClip,
                        onSaveOnly = onSaveMidiClipOnly,
                        onSend = onSendMidiClip,
                    )
                }
                HorizontalDivider()
            }

            // 2. CONDITIONAL RECORD CLIP PREVIEW STRIP (only while recording/staged/uploading)
            if (clipState !is ClipCaptureState.Idle) {
                Box(modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp)) {
                    AudioClipStrip(
                        clipState = clipState,
                        destinationLabel = clipDestinationLabel.ifBlank { contextLabel },
                        hasCaption = draftText.isNotBlank(),
                        previewProgress = clipPreviewProgress,
                        mediaVolumeWarning = clipMediaVolumeWarning,
                        onStopRecording = onStopClipRecording,
                        onTogglePreview = onToggleClipPreview,
                        onToggleAutoLevel = onToggleClipAutoLevel,
                        onDiscardClip = onDiscardClip,
                        onSaveClipOnly = onSaveClipOnly,
                        onSendClip = onSendClip,
                    )
                }
                HorizontalDivider()
            }

            // 3. SINGLE-ROW BOTTOM CONTROL DECK (back + context name combined directly with
            // controls on one tight line above the Android nav bar & physical stand ledge).
            Surface(
                tonalElevation = 6.dp,
                shadowElevation = 6.dp,
                modifier = Modifier
                    .fillMaxWidth()
                    .navigationBarsPadding(),
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 8.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    // Pinned Back arrow + active context name (stays visible even on narrow phones).
                    FilledTonalIconButton(
                        onClick = onExitStand,
                        modifier = Modifier.size(40.dp),
                    ) {
                        Icon(
                            Icons.AutoMirrored.Filled.ArrowBack,
                            contentDescription = "Back to Chat",
                            modifier = Modifier.size(18.dp),
                        )
                    }
                    Surface(
                        onClick = onOpenContexts,
                        shape = RoundedCornerShape(8.dp),
                        color = MaterialTheme.colorScheme.surfaceContainerHigh,
                        modifier = Modifier.widthIn(max = 156.dp),
                    ) {
                        Row(
                            modifier = Modifier.padding(horizontal = 8.dp, vertical = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            if (isOffline) {
                                Icon(
                                    imageVector = Icons.Default.CloudOff,
                                    contentDescription = "Offline cached score",
                                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                    modifier = Modifier.size(14.dp),
                                )
                            }
                            Text(
                                text = contextLabel.ifBlank { "Context" },
                                style = MaterialTheme.typography.labelLarge,
                                fontWeight = FontWeight.SemiBold,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }

                    // Controls share the exact same bottom row (scrollable only on narrow phones).
                    Row(
                        modifier = Modifier
                            .weight(1f)
                            .horizontalScroll(rememberScrollState()),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        // Live 60 fps BeatSync + Hardware Latency Pill (taps open A/V Sync & Telemetry sheet)
                        BeatSyncPill(
                            active = beatSnapshot.active,
                            bpm = beatSnapshot.bpm,
                            visualBeat = visualBeat,
                            latencyMs = hardwareMetrics.measuredLatencyMs + manualNudgeMs,
                            onClick = {
                                onRefreshTelemetry()
                                showSyncSheet = true
                            },
                        )

                        // Explicit raw WAV Record Clip control
                        val isRecordingClip = clipState is ClipCaptureState.Recording
                        val clipSending = clipState is ClipCaptureState.Sending
                        if (isRecordingClip) {
                            Button(
                                onClick = onStopClipRecording,
                                colors = ButtonDefaults.buttonColors(containerColor = MaterialTheme.colorScheme.error),
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 8.dp),
                                modifier = Modifier.height(40.dp),
                            ) {
                                Icon(Icons.Default.Stop, contentDescription = null, modifier = Modifier.size(18.dp))
                                Spacer(Modifier.width(4.dp))
                                Text("Stop clip", maxLines = 1, softWrap = false)
                            }
                        } else {
                            OutlinedIconButton(
                                onClick = onStartClipRecording,
                                enabled = !clipSending,
                                modifier = Modifier.size(40.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Default.FiberManualRecord,
                                    contentDescription = "Record audio clip",
                                    tint = MaterialTheme.colorScheme.error,
                                    modifier = Modifier.size(16.dp),
                                )
                            }
                        }

                        // Visible tally when remote mic opt-in is armed (1-tap disarms immediately)
                        if (remoteMicArmed) {
                            FilterChip(
                                selected = true,
                                onClick = {
                                    if (isRecordingClip) onStopClipRecording()
                                    onRemoteMicArmedChange(false)
                                },
                                leadingIcon = {
                                    Icon(
                                        imageVector = Icons.Default.Mic,
                                        contentDescription = null,
                                        modifier = Modifier.size(16.dp),
                                    )
                                },
                                label = {
                                    Text(
                                        text = if (isRecordingClip) "Remote REC" else "Mic armed",
                                        maxLines = 1,
                                        softWrap = false,
                                    )
                                },
                            )
                        }

                        // Quiet local audio/TTS (distinct from Interrupt turn)
                        if (isSpeaking || isAudioPlaying) {
                            FilledTonalButton(
                                onClick = onStopAllAudio,
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 6.dp),
                                modifier = Modifier.height(40.dp),
                            ) {
                                Icon(Icons.Default.Stop, contentDescription = null, modifier = Modifier.size(16.dp))
                                Spacer(Modifier.width(4.dp))
                                Text("Quiet", maxLines = 1, softWrap = false)
                            }
                        }

                        // USB MIDI capture pill (only visible when a class-compliant keyboard like RD-2000 is plugged in)
                        if (midiState.connectedDeviceName != null) {
                            AssistChip(
                                onClick = { onCaptureMidiWindow(30) },
                                enabled = midiState.bufferedNoteCount > 0,
                                leadingIcon = {
                                    Icon(Icons.Default.Piano, contentDescription = null, modifier = Modifier.size(16.dp))
                                },
                                label = {
                                    val notePart = midiState.lastNoteName?.let { " $it" } ?: ""
                                    val countPart = if (midiState.bufferedNoteCount > 0) " · ${midiState.bufferedNoteCount}n" else ""
                                    Text(
                                        text = "MIDI$notePart$countPart",
                                        maxLines = 1,
                                        softWrap = false,
                                    )
                                },
                            )
                        }

                        // Audio Monitor toggle (compact icon)
                        if (audioMonitorEnabled) {
                            FilledTonalIconButton(
                                onClick = onToggleAudioMonitor,
                                modifier = Modifier.size(40.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Default.Headphones,
                                    contentDescription = "Audio monitor on — tap to mute",
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        } else {
                            OutlinedIconButton(
                                onClick = onToggleAudioMonitor,
                                modifier = Modifier.size(40.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Default.HeadsetOff,
                                    contentDescription = "Audio monitor off — tap to enable",
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        }

                        // TTS toggle (compact icon)
                        if (speakerEnabled) {
                            FilledTonalIconButton(
                                onClick = onToggleSpeaker,
                                modifier = Modifier.size(40.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.AutoMirrored.Filled.VolumeUp,
                                    contentDescription = "TTS on — tap to mute",
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        } else {
                            OutlinedIconButton(
                                onClick = onToggleSpeaker,
                                modifier = Modifier.size(40.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.AutoMirrored.Filled.VolumeOff,
                                    contentDescription = "TTS off — tap to enable",
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        }

                        // Feed side drawer toggle (wide tablet, compact icon)
                        if (isWideTablet && subMode == StandSubMode.Music) {
                            if (feedOpen) {
                                FilledTonalIconButton(
                                    onClick = { feedOpen = false },
                                    modifier = Modifier.size(40.dp),
                                ) {
                                    Icon(
                                        imageVector = Icons.AutoMirrored.Filled.Chat,
                                        contentDescription = "Hide live feed",
                                        modifier = Modifier.size(18.dp),
                                    )
                                }
                            } else {
                                OutlinedIconButton(
                                    onClick = { feedOpen = true },
                                    modifier = Modifier.size(40.dp),
                                ) {
                                    Icon(
                                        imageVector = Icons.AutoMirrored.Filled.Chat,
                                        contentDescription = "Show live feed",
                                        modifier = Modifier.size(18.dp),
                                    )
                                }
                            }
                        }

                        // Quick Lenovo Reading Mode cycle (Off -> Color -> B&W) when available & granted
                        if (standDisplayCapabilities.supportsLenovoReadingMode && standDisplayCapabilities.hasWriteSecureSettings) {
                            FilterChip(
                                selected = standReadingMode != StandReadingMode.Off,
                                onClick = { onStandReadingModeChange(standReadingMode.next()) },
                                leadingIcon = {
                                    Icon(
                                        imageVector = Icons.Default.AutoStories,
                                        contentDescription = null,
                                        modifier = Modifier.size(16.dp),
                                    )
                                },
                                label = {
                                    Text(
                                        text = when (standReadingMode) {
                                            StandReadingMode.Off -> "Paper off"
                                            StandReadingMode.Color -> "Paper"
                                            StandReadingMode.BlackWhite -> "B&W"
                                        },
                                        maxLines = 1,
                                        softWrap = false,
                                    )
                                },
                            )
                        }

                        // Sub-mode toggle: Music Stand vs Agent Watch
                        FilterChip(
                            selected = subMode == StandSubMode.Watch,
                            onClick = {
                                subMode = if (subMode == StandSubMode.Music) StandSubMode.Watch else StandSubMode.Music
                            },
                            leadingIcon = {
                                Icon(
                                    imageVector = if (subMode == StandSubMode.Music) Icons.Default.Visibility else Icons.Default.MusicNote,
                                    contentDescription = null,
                                    modifier = Modifier.size(16.dp),
                                )
                            },
                            label = {
                                Text(
                                    text = if (subMode == StandSubMode.Music) "Watch" else "Score",
                                    maxLines = 1,
                                    softWrap = false,
                                )
                            },
                        )
                    }
                }
            }
        }
    }

    if (showSyncSheet) {
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { showSyncSheet = false },
            sheetState = sheetState,
        ) {
            AvSyncTelemetrySheet(
                hardwareMetrics = hardwareMetrics,
                displayHz = displayHz,
                manualNudgeMs = manualNudgeMs,
                telemetry = standTelemetry,
                standReadingMode = standReadingMode,
                standBrightnessMode = standBrightnessMode,
                standDisplayCapabilities = standDisplayCapabilities,
                remoteMicArmed = remoteMicArmed,
                onRemoteMicArmedChange = onRemoteMicArmedChange,
                onStandReadingModeChange = onStandReadingModeChange,
                onStandBrightnessModeChange = onStandBrightnessModeChange,
                onManualNudgeChange = onManualNudgeChange,
                onCopyTelemetry = onCopyTelemetry,
                onRefreshTelemetry = onRefreshTelemetry,
                onClose = { showSyncSheet = false },
            )
        }
    }
}

@Composable
private fun BeatSyncPill(
    active: Boolean,
    bpm: Double,
    visualBeat: Double,
    latencyMs: Long,
    onClick: () -> Unit,
) {
    val wholeBeat = floor(visualBeat).toInt().coerceAtLeast(0)
    val beatInBar = (wholeBeat % 4) + 1
    val barNumber = (wholeBeat / 4) + 1
    val rolling = active && bpm > 0.0

    Surface(
        onClick = onClick,
        shape = RoundedCornerShape(10.dp),
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        tonalElevation = 2.dp,
    ) {
        Row(
            modifier = Modifier
                .padding(horizontal = 8.dp, vertical = 7.dp)
                .widthIn(min = 148.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            Text(
                text = if (rolling) "${bpm.roundToInt()} · B$barNumber" else "Sync",
                style = MaterialTheme.typography.labelMedium,
                fontFamily = FontFamily.Monospace,
                fontWeight = if (rolling) FontWeight.SemiBold else FontWeight.Normal,
                color = if (rolling) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                softWrap = false,
                modifier = Modifier.widthIn(min = 48.dp),
            )
            // Fixed 10dp slots so pulsing never shifts layout width by even 1px.
            Row(horizontalArrangement = Arrangement.spacedBy(3.dp)) {
                for (i in 1..4) {
                    val lit = rolling && i == beatInBar
                    Box(
                        modifier = Modifier.size(10.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Box(
                            modifier = Modifier
                                .size(if (lit) 9.dp else 6.dp)
                                .clip(CircleShape)
                                .background(
                                    when {
                                        lit -> MaterialTheme.colorScheme.primary
                                        rolling -> MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.35f)
                                        else -> MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.18f)
                                    },
                                ),
                        )
                    }
                }
            }
            Text(
                text = "${latencyMs}ms",
                style = MaterialTheme.typography.labelSmall,
                fontFamily = FontFamily.Monospace,
                color = MaterialTheme.colorScheme.primary,
                maxLines = 1,
                softWrap = false,
            )
        }
    }
}

@Composable
private fun MusicStandCanvas(
    selection: dev.kaijutsu.android.core.StandChartSelection,
    pinnedKey: String?,
    selectedVoiceId: String?,
    staffScalePct: Int,
    pageTurnMode: Boolean,
    currentPage: Int,
    onPageCountChanged: (Int) -> Unit,
    onPageChange: (Int) -> Unit,
    onSelectChart: (StandChartItem) -> Unit,
    onSelectVoice: (String?) -> Unit,
    onTogglePin: () -> Unit,
    onFollowPending: (StandChartItem) -> Unit,
    onDismissPending: (StandChartItem) -> Unit,
    onScaleChange: (Int) -> Unit,
    onTogglePageMode: () -> Unit,
    onMeasureAbcSystems: suspend (String, Int, Int, String?) -> Result<AbcLayoutManifest>,
    onLoadAbcSystemBitmap: suspend (String, Int, Int, Int, String?) -> Result<Bitmap>,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    Surface(color = StandPaperBg, modifier = modifier) {
        Column(modifier = Modifier.fillMaxSize()) {
            // Slim paper-integrated chart strip right at the top
            Surface(color = StandPaperBar, modifier = Modifier.fillMaxWidth()) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 10.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    LazyRow(
                        modifier = Modifier.weight(1f),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        items(selection.charts, key = { it.key }) { item ->
                            val selected = item.key == selection.active?.key
                            Surface(
                                onClick = { onSelectChart(item) },
                                shape = RoundedCornerShape(16.dp),
                                color = if (selected) StandInk else Color.White.copy(alpha = 0.8f),
                            ) {
                                Text(
                                    text = item.shortTabLabel,
                                    color = if (selected) Color.White else StandInk,
                                    style = MaterialTheme.typography.labelMedium,
                                    maxLines = 1,
                                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 5.dp),
                                )
                            }
                        }
                    }

                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                        modifier = Modifier.padding(start = 8.dp),
                    ) {
                        Surface(
                            onClick = onTogglePin,
                            shape = RoundedCornerShape(8.dp),
                            color = if (pinnedKey != null) StandInk else Color.White,
                        ) {
                            Row(
                                modifier = Modifier.padding(horizontal = 8.dp, vertical = 5.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                if (pinnedKey != null) {
                                    Icon(
                                        Icons.Default.PushPin,
                                        contentDescription = null,
                                        tint = Color.White,
                                        modifier = Modifier.size(14.dp),
                                    )
                                    Spacer(Modifier.width(3.dp))
                                }
                                Text(
                                    text = if (pinnedKey != null) "Pinned" else "Follow",
                                    color = if (pinnedKey != null) Color.White else StandInk,
                                    style = MaterialTheme.typography.labelSmall,
                                )
                            }
                        }
                        Surface(
                            onClick = { onScaleChange((staffScalePct - 10).coerceAtLeast(75)) },
                            shape = RoundedCornerShape(8.dp),
                            color = Color.White,
                        ) {
                            Text("A−", color = StandInk, style = MaterialTheme.typography.labelMedium, modifier = Modifier.padding(horizontal = 8.dp, vertical = 5.dp))
                        }
                        Text(
                            text = "$staffScalePct%",
                            color = StandInk.copy(alpha = 0.7f),
                            style = MaterialTheme.typography.labelSmall,
                            fontFamily = FontFamily.Monospace,
                        )
                        Surface(
                            onClick = { onScaleChange((staffScalePct + 10).coerceAtMost(150)) },
                            shape = RoundedCornerShape(8.dp),
                            color = Color.White,
                        ) {
                            Text("A+", color = StandInk, style = MaterialTheme.typography.labelMedium, modifier = Modifier.padding(horizontal = 8.dp, vertical = 5.dp))
                        }
                        Surface(
                            onClick = onTogglePageMode,
                            shape = RoundedCornerShape(8.dp),
                            color = Color.White,
                        ) {
                            Text(
                                text = if (pageTurnMode) "Page" else "Scroll",
                                color = StandInk,
                                style = MaterialTheme.typography.labelSmall,
                                modifier = Modifier.padding(horizontal = 8.dp, vertical = 5.dp),
                            )
                        }
                    }
                }
            }

            // Non-yanking banner when Pinned and agent posts a newer chart
            selection.pendingNewer?.let { newer ->
                Surface(
                    color = MaterialTheme.colorScheme.secondaryContainer,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 12.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(
                            text = "New chart ready: ${newer.visual.displayTitle}",
                            style = MaterialTheme.typography.labelLarge,
                            color = MaterialTheme.colorScheme.onSecondaryContainer,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            Button(
                                onClick = { onFollowPending(newer) },
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp),
                            ) {
                                Text("Show now")
                            }
                            TextButton(onClick = { onDismissPending(newer) }) {
                                Text("Keep pinned")
                            }
                        }
                    }
                }
            }

            val active = selection.active
            if (active == null || active.visual.source.isNullOrBlank()) {
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxWidth()
                        .padding(24.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Icon(
                            Icons.Default.MusicNote,
                            contentDescription = null,
                            tint = StandInk.copy(alpha = 0.35f),
                            modifier = Modifier.size(48.dp),
                        )
                        Text(
                            text = "Music Stand Ready",
                            style = MaterialTheme.typography.titleLarge,
                            color = StandInk,
                            fontWeight = FontWeight.SemiBold,
                        )
                        Text(
                            text = "Any ABC chart posted in this context appears right here at eye level. Bluetooth page-turner pedals and 1-tap turns are armed.",
                            style = MaterialTheme.typography.bodyMedium,
                            color = StandInk.copy(alpha = 0.7f),
                        )
                    }
                }
                return@Column
            }

            // Per-system measured canvas
            BoxWithConstraints(
                modifier = Modifier
                    .weight(1f)
                    .fillMaxWidth()
                    .padding(horizontal = 12.dp, vertical = 8.dp),
            ) {
                val widthPx = with(density) { maxWidth.toPx().toInt().coerceIn(480, 2240) }
                val heightPx = with(density) { (maxHeight - 36.dp).toPx().toInt().coerceAtLeast(240) }
                val source = active.visual.source
                var manifest by remember(source, widthPx, staffScalePct, selectedVoiceId) {
                    mutableStateOf<AbcLayoutManifest?>(null)
                }
                var error by remember(source, widthPx, staffScalePct, selectedVoiceId) {
                    mutableStateOf<String?>(null)
                }

                LaunchedEffect(source, widthPx, staffScalePct, selectedVoiceId) {
                    error = null
                    onMeasureAbcSystems(source, widthPx, staffScalePct, selectedVoiceId)
                        .onSuccess { m -> manifest = m }
                        .onFailure { e -> error = e.message ?: "ABC layout failed" }
                }

                when {
                    error != null -> {
                        Text(
                            text = error ?: "Unable to engrave score",
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.align(Alignment.Center),
                        )
                    }
                    manifest == null -> {
                        Column(
                            modifier = Modifier.align(Alignment.Center),
                            horizontalAlignment = Alignment.CenterHorizontally,
                        ) {
                            LinearProgressIndicator(modifier = Modifier.width(220.dp))
                            Spacer(Modifier.height(8.dp))
                            Text("Engraving ${active.visual.displayTitle}…", color = StandInk.copy(alpha = 0.7f))
                        }
                    }
                    else -> {
                        val m = manifest!!
                        val pages = remember(m, heightPx) {
                            StandState.paginateSystems(m.systems, availableHeightPx = heightPx, systemGapPx = 20)
                        }
                        LaunchedEffect(pages.size) {
                            onPageCountChanged(pages.size)
                        }

                        Column(modifier = Modifier.fillMaxSize()) {
                            // Subtle score title + multi-voice Part picker + page counter row
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(bottom = 4.dp),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(
                                    text = active.visual.displayTitle,
                                    color = StandInk,
                                    style = MaterialTheme.typography.titleMedium,
                                    fontWeight = FontWeight.Bold,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.weight(1f),
                                )
                                if (m.voices.size >= 2 || m.missingVoice != null) {
                                    var partMenuOpen by remember { mutableStateOf(false) }
                                    val activeVoiceMeta = m.activeVoice?.let { id ->
                                        m.voices.firstOrNull { it.id.equals(id, ignoreCase = true) }
                                    }
                                    Box {
                                        Surface(
                                            onClick = { partMenuOpen = true },
                                            shape = RoundedCornerShape(10.dp),
                                            color = when {
                                                m.missingVoice != null -> MaterialTheme.colorScheme.errorContainer
                                                activeVoiceMeta != null -> StandInk
                                                else -> StandPaperBar
                                            },
                                        ) {
                                            Text(
                                                text = when {
                                                    m.missingVoice != null -> "Part '${m.missingVoice}' missing"
                                                    activeVoiceMeta != null -> "Part: ${activeVoiceMeta.label}"
                                                    else -> "Part: Full Score (${m.voices.size})"
                                                },
                                                color = when {
                                                    m.missingVoice != null -> MaterialTheme.colorScheme.onErrorContainer
                                                    activeVoiceMeta != null -> Color.White
                                                    else -> StandInk
                                                },
                                                style = MaterialTheme.typography.labelMedium,
                                                fontWeight = FontWeight.SemiBold,
                                                maxLines = 1,
                                                modifier = Modifier.padding(horizontal = 10.dp, vertical = 5.dp),
                                            )
                                        }
                                        DropdownMenu(
                                            expanded = partMenuOpen,
                                            onDismissRequest = { partMenuOpen = false },
                                        ) {
                                            DropdownMenuItem(
                                                text = {
                                                    Text(
                                                        if (m.voices.size >= 2) {
                                                            "Full Score (All ${m.voices.size} parts)"
                                                        } else {
                                                            "Full Score"
                                                        },
                                                    )
                                                },
                                                onClick = {
                                                    partMenuOpen = false
                                                    onSelectVoice(null)
                                                },
                                            )
                                            m.voices.forEach { voice ->
                                                DropdownMenuItem(
                                                    text = { Text("${voice.label} (V:${voice.id})") },
                                                    onClick = {
                                                        partMenuOpen = false
                                                        onSelectVoice(voice.id)
                                                    },
                                                )
                                            }
                                        }
                                    }
                                }
                                if (m.missingVoice == null && pageTurnMode && pages.isNotEmpty()) {
                                    Row(verticalAlignment = Alignment.CenterVertically) {
                                        IconButton(
                                            onClick = { onPageChange(currentPage - 1) },
                                            enabled = currentPage > 0,
                                            modifier = Modifier.size(32.dp),
                                        ) {
                                            Icon(Icons.Default.ChevronLeft, contentDescription = "Previous page", tint = StandInk)
                                        }
                                        Text(
                                            text = "Page ${currentPage + 1} / ${pages.size}",
                                            color = StandInk.copy(alpha = 0.75f),
                                            style = MaterialTheme.typography.labelMedium,
                                            fontFamily = FontFamily.Monospace,
                                        )
                                        IconButton(
                                            onClick = { onPageChange(currentPage + 1) },
                                            enabled = currentPage + 1 < pages.size,
                                            modifier = Modifier.size(32.dp),
                                        ) {
                                            Icon(Icons.Default.ChevronRight, contentDescription = "Next page", tint = StandInk)
                                        }
                                    }
                                }
                            }

                            if (m.missingVoice != null) {
                                Box(
                                    modifier = Modifier
                                        .weight(1f)
                                        .fillMaxWidth()
                                        .padding(20.dp),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Surface(
                                        shape = RoundedCornerShape(16.dp),
                                        color = MaterialTheme.colorScheme.errorContainer,
                                        tonalElevation = 2.dp,
                                    ) {
                                        Column(
                                            modifier = Modifier.padding(20.dp),
                                            verticalArrangement = Arrangement.spacedBy(10.dp),
                                        ) {
                                            Text(
                                                text = "Part '${m.missingVoice}' is not in this chart",
                                                style = MaterialTheme.typography.titleMedium,
                                                fontWeight = FontWeight.Bold,
                                                color = MaterialTheme.colorScheme.onErrorContainer,
                                            )
                                            Text(
                                                text = "This stand stays paused rather than silently substituting a different part. Choose an available part or switch to Full Score:",
                                                style = MaterialTheme.typography.bodyMedium,
                                                color = MaterialTheme.colorScheme.onErrorContainer,
                                            )
                                            FlowRow(
                                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                                verticalArrangement = Arrangement.spacedBy(8.dp),
                                            ) {
                                                m.voices.forEach { voice ->
                                                    Button(onClick = { onSelectVoice(voice.id) }) {
                                                        Text("${voice.label} (V:${voice.id})")
                                                    }
                                                }
                                                OutlinedButton(onClick = { onSelectVoice(null) }) {
                                                    Text("View Full Score")
                                                }
                                            }
                                        }
                                    }
                                }
                            } else if (pageTurnMode && pages.isNotEmpty()) {
                                val safePage = currentPage.coerceIn(0, pages.lastIndex)
                                val visibleRange = pages[safePage]
                                Box(modifier = Modifier.weight(1f).fillMaxWidth()) {
                                    Column(
                                        modifier = Modifier.fillMaxSize(),
                                        verticalArrangement = Arrangement.spacedBy(8.dp),
                                    ) {
                                        for (sysIdx in visibleRange) {
                                            EngravedSystemImage(
                                                abcSource = source,
                                                systemIndex = sysIdx,
                                                widthPx = widthPx,
                                                staffScalePct = staffScalePct,
                                                voiceFilter = selectedVoiceId,
                                                onLoadAbcSystemBitmap = onLoadAbcSystemBitmap,
                                            )
                                        }
                                    }
                                    // 1-tap invisible page-turn overlay: left 25% = prev, right 75% = next.
                                    if (pages.size > 1) {
                                        Row(modifier = Modifier.fillMaxSize()) {
                                            Box(
                                                modifier = Modifier
                                                    .weight(1f)
                                                    .fillMaxHeight()
                                                    .clickable(
                                                        interactionSource = remember { MutableInteractionSource() },
                                                        indication = null,
                                                    ) {
                                                        if (safePage > 0) onPageChange(safePage - 1)
                                                    },
                                            )
                                            Box(
                                                modifier = Modifier
                                                    .weight(3f)
                                                    .fillMaxHeight()
                                                    .clickable(
                                                        interactionSource = remember { MutableInteractionSource() },
                                                        indication = null,
                                                    ) {
                                                        if (safePage + 1 < pages.size) onPageChange(safePage + 1)
                                                    },
                                            )
                                        }
                                    }
                                }
                            } else {
                                LazyColumn(
                                    modifier = Modifier.weight(1f).fillMaxWidth(),
                                    verticalArrangement = Arrangement.spacedBy(8.dp),
                                ) {
                                    items(m.systems, key = { it.index }) { sys ->
                                        EngravedSystemImage(
                                            abcSource = source,
                                            systemIndex = sys.index,
                                            widthPx = widthPx,
                                            staffScalePct = staffScalePct,
                                            voiceFilter = selectedVoiceId,
                                            onLoadAbcSystemBitmap = onLoadAbcSystemBitmap,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun EngravedSystemImage(
    abcSource: String,
    systemIndex: Int,
    widthPx: Int,
    staffScalePct: Int,
    voiceFilter: String?,
    onLoadAbcSystemBitmap: suspend (String, Int, Int, Int, String?) -> Result<Bitmap>,
) {
    var bmp by remember(abcSource, systemIndex, widthPx, staffScalePct, voiceFilter) {
        mutableStateOf<Bitmap?>(null)
    }
    LaunchedEffect(abcSource, systemIndex, widthPx, staffScalePct, voiceFilter) {
        onLoadAbcSystemBitmap(abcSource, systemIndex, widthPx, staffScalePct, voiceFilter)
            .onSuccess { bmp = it }
    }
    if (bmp != null) {
        Image(
            bitmap = bmp!!.asImageBitmap(),
            contentDescription = "Staff system ${systemIndex + 1}",
            contentScale = ContentScale.FillWidth,
            modifier = Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(6.dp)),
        )
    } else {
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(84.dp)
                .clip(RoundedCornerShape(6.dp))
                .background(StandPaperBar.copy(alpha = 0.5f)),
            contentAlignment = Alignment.Center,
        ) {
            Text("…", color = StandInk.copy(alpha = 0.4f))
        }
    }
}

@Composable
private fun StandSideFeed(
    blocks: List<MobileBlock>,
    turnInFlight: Boolean,
    loadingAudioHash: String?,
    onPlayAudioClip: (MobileAudioRef) -> Unit,
    onLoadVisualBitmap: suspend (MobileVisual, Int) -> Result<Bitmap>,
    onOpenFullscreenVisual: (MobileVisual) -> Unit,
    modifier: Modifier = Modifier,
) {
    Surface(tonalElevation = 1.dp, modifier = modifier) {
        Column(modifier = Modifier.fillMaxSize().padding(10.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth().padding(bottom = 8.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Live Feed", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                Text(
                    text = if (turnInFlight) "Working…" else "Idle",
                    style = MaterialTheme.typography.labelSmall,
                    color = if (turnInFlight) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            val recent = remember(blocks) { blocks.takeLast(24).reversed() }
            LazyColumn(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                items(recent, key = { it.id }) { block ->
                    Card(
                        colors = CardDefaults.cardColors(
                            containerColor = if (block.role == "user") {
                                MaterialTheme.colorScheme.primaryContainer
                            } else {
                                MaterialTheme.colorScheme.surfaceContainerLow
                            },
                        ),
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Column(modifier = Modifier.padding(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(
                                text = "${block.role} · ${block.kind}",
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                            Text(
                                text = block.text.take(260),
                                style = MaterialTheme.typography.bodySmall,
                                maxLines = 6,
                                overflow = TextOverflow.Ellipsis,
                            )
                            block.visuals.filter { it.kind != "abc_score" }.forEach { visual ->
                                InlineVisualCard(
                                    visual = visual,
                                    onLoadBitmap = onLoadVisualBitmap,
                                    onOpenFullscreen = onOpenFullscreenVisual,
                                    onPlayAudioClip = onPlayAudioClip,
                                )
                            }
                            if (block.audioClips.isNotEmpty()) {
                                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                    block.audioClips.forEach { clip ->
                                        AssistChip(
                                            onClick = { onPlayAudioClip(clip) },
                                            enabled = loadingAudioHash != clip.hash,
                                            leadingIcon = {
                                                Icon(Icons.Default.PlayArrow, contentDescription = null, modifier = Modifier.size(16.dp))
                                            },
                                            label = { Text(clip.label, maxLines = 1) },
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun AgentWatchCanvas(
    contextLabel: String,
    connectionSummary: String,
    turnInFlight: Boolean,
    blocks: List<MobileBlock>,
    asks: List<MobileAskRow>,
    loadingAudioHash: String?,
    isWide: Boolean,
    onPlayAudioClip: (MobileAudioRef) -> Unit,
    onAllowAskOnce: (String) -> Unit,
    onDenyAsk: (String, String?) -> Unit,
    onLoadVisualBitmap: suspend (MobileVisual, Int) -> Result<Bitmap>,
    onOpenFullscreenVisual: (MobileVisual) -> Unit,
    modifier: Modifier = Modifier,
) {
    val openAsks = remember(asks) { asks.filter { it.isOpen && it.offer.review } }
    val recentBlocks = remember(blocks) { blocks.takeLast(12).reversed() }

    Column(
        modifier = modifier
            .fillMaxSize()
            .padding(12.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column {
                Text(
                    text = "Agent Watch · ${contextLabel.ifBlank { "No context" }}",
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.SemiBold,
                )
                Text(
                    text = "$connectionSummary · ${if (turnInFlight) "Turn running" else "Idle"}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (openAsks.isNotEmpty()) {
                Surface(
                    shape = RoundedCornerShape(12.dp),
                    color = MaterialTheme.colorScheme.tertiaryContainer,
                ) {
                    Text(
                        text = "${openAsks.size} ask(s) waiting",
                        style = MaterialTheme.typography.labelMedium,
                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                    )
                }
            }
        }

        if (isWide) {
            Row(
                modifier = Modifier.weight(1f).fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                WatchBlocksColumn(
                    blocks = recentBlocks,
                    loadingAudioHash = loadingAudioHash,
                    onPlayAudioClip = onPlayAudioClip,
                    onLoadVisualBitmap = onLoadVisualBitmap,
                    onOpenFullscreenVisual = onOpenFullscreenVisual,
                    modifier = Modifier.weight(1.4f).fillMaxHeight(),
                )
                WatchAsksColumn(
                    openAsks = openAsks,
                    onAllowAskOnce = onAllowAskOnce,
                    onDenyAsk = onDenyAsk,
                    modifier = Modifier.weight(1f).fillMaxHeight(),
                )
            }
        } else {
            if (openAsks.isNotEmpty()) {
                WatchAsksColumn(
                    openAsks = openAsks.take(2),
                    onAllowAskOnce = onAllowAskOnce,
                    onDenyAsk = onDenyAsk,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
            WatchBlocksColumn(
                blocks = recentBlocks,
                loadingAudioHash = loadingAudioHash,
                onPlayAudioClip = onPlayAudioClip,
                onLoadVisualBitmap = onLoadVisualBitmap,
                onOpenFullscreenVisual = onOpenFullscreenVisual,
                modifier = Modifier.weight(1f).fillMaxWidth(),
            )
        }
    }
}

@Composable
private fun WatchBlocksColumn(
    blocks: List<MobileBlock>,
    loadingAudioHash: String?,
    onPlayAudioClip: (MobileAudioRef) -> Unit,
    onLoadVisualBitmap: suspend (MobileVisual, Int) -> Result<Bitmap>,
    onOpenFullscreenVisual: (MobileVisual) -> Unit,
    modifier: Modifier = Modifier,
) {
    LazyColumn(
        modifier = modifier,
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        items(blocks, key = { it.id }) { block ->
            ElevatedCard(modifier = Modifier.fillMaxWidth()) {
                Column(modifier = Modifier.padding(10.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(
                        text = "${block.role} · ${block.kind} · ${block.status}",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Text(
                        text = block.text,
                        style = MaterialTheme.typography.bodyMedium,
                        fontFamily = if (block.kind == "tool_call" || block.kind == "tool_result") FontFamily.Monospace else FontFamily.Default,
                        maxLines = 10,
                        overflow = TextOverflow.Ellipsis,
                    )
                    block.visuals.forEach { v ->
                        InlineVisualCard(
                            visual = v,
                            onLoadBitmap = onLoadVisualBitmap,
                            onOpenFullscreen = onOpenFullscreenVisual,
                            onPlayAudioClip = onPlayAudioClip,
                        )
                    }
                    if (block.audioClips.isNotEmpty()) {
                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            block.audioClips.forEach { clip ->
                                AssistChip(
                                    onClick = { onPlayAudioClip(clip) },
                                    enabled = loadingAudioHash != clip.hash,
                                    label = { Text(clip.label) },
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun WatchAsksColumn(
    openAsks: List<MobileAskRow>,
    onAllowAskOnce: (String) -> Unit,
    onDenyAsk: (String, String?) -> Unit,
    modifier: Modifier = Modifier,
) {
    LazyColumn(
        modifier = modifier,
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        if (openAsks.isEmpty()) {
            item {
                Card(modifier = Modifier.fillMaxWidth()) {
                    Text(
                        text = "No pending approvals.",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(14.dp),
                    )
                }
            }
        } else {
            items(openAsks, key = { it.requestId }) { ask ->
                ElevatedCard(modifier = Modifier.fillMaxWidth()) {
                    Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(
                            text = "${ask.performer ?: "agent"} · ${ask.contextLabel ?: ask.origin}",
                            style = MaterialTheme.typography.labelLarge,
                            fontWeight = FontWeight.SemiBold,
                        )
                        if (ask.statements.isNotEmpty()) {
                            Text(
                                text = ask.statements.joinToString("\n"),
                                style = MaterialTheme.typography.bodySmall,
                                fontFamily = FontFamily.Monospace,
                            )
                        } else if (ask.description.isNotBlank()) {
                            Text(ask.description, style = MaterialTheme.typography.bodySmall)
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Button(onClick = { onAllowAskOnce(ask.requestId) }) {
                                Text("Allow Once")
                            }
                            OutlinedButton(onClick = { onDenyAsk(ask.requestId, null) }) {
                                Text("Deny")
                            }
                        }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun AvSyncTelemetrySheet(
    hardwareMetrics: AudioHardwareMetrics,
    displayHz: Int,
    manualNudgeMs: Long,
    telemetry: MobileStandTelemetry?,
    standReadingMode: StandReadingMode,
    standBrightnessMode: StandBrightnessMode,
    standDisplayCapabilities: StandDisplayCapabilities,
    remoteMicArmed: Boolean,
    onRemoteMicArmedChange: (Boolean) -> Unit,
    onStandReadingModeChange: (StandReadingMode) -> Unit,
    onStandBrightnessModeChange: (StandBrightnessMode) -> Unit,
    onManualNudgeChange: (Long) -> Unit,
    onCopyTelemetry: () -> Unit,
    onRefreshTelemetry: () -> Unit,
    onClose: () -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 20.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text("Stand Display & A/V Sync", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
            IconButton(onClick = onClose) {
                Icon(Icons.Default.Close, contentDescription = "Close")
            }
        }

        // Stand Mode display controls: brightness override + Lenovo Reading Mode
        Card(modifier = Modifier.fillMaxWidth()) {
            Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Icon(Icons.Default.Brightness6, contentDescription = null, modifier = Modifier.size(18.dp))
                    Text("Stand brightness", style = MaterialTheme.typography.labelLarge)
                }
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    StandBrightnessMode.entries.forEach { mode ->
                        FilterChip(
                            selected = standBrightnessMode == mode,
                            onClick = { onStandBrightnessModeChange(mode) },
                            label = { Text(mode.label) },
                        )
                    }
                }
                if (standDisplayCapabilities.supportsLenovoReadingMode) {
                    HorizontalDivider()
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(Icons.Default.AutoStories, contentDescription = null, modifier = Modifier.size(18.dp))
                        Text("Lenovo Reading Mode (30 Hz paper)", style = MaterialTheme.typography.labelLarge)
                    }
                    if (standDisplayCapabilities.hasWriteSecureSettings) {
                        FlowRow(
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            verticalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            StandReadingMode.entries.forEach { mode ->
                                FilterChip(
                                    selected = standReadingMode == mode,
                                    onClick = { onStandReadingModeChange(mode) },
                                    label = { Text(mode.label) },
                                )
                            }
                        }
                    } else {
                        Text(
                            text = "Grant once via ADB to auto-toggle in Stand Mode: adb shell pm grant dev.kaijutsu.android android.permission.WRITE_SECURE_SETTINGS",
                            style = MaterialTheme.typography.bodySmall,
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                HorizontalDivider()
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Column(modifier = Modifier.weight(1f).padding(end = 12.dp)) {
                        Text("Allow remote mic (Stand Mode)", style = MaterialTheme.typography.labelLarge)
                        Text(
                            text = "Lets agents trigger CAS clip capture while in Stand Mode. Disarms automatically if you leave Stand Mode.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Switch(
                        checked = remoteMicArmed,
                        onCheckedChange = onRemoteMicArmedChange,
                    )
                }
            }
        }

        val clockSummary = telemetry?.let { t ->
            val off = t.clockOffsetMs?.let { String.format("%+.1f ms", it) } ?: "unsampled"
            val unc = t.clockUncertaintyMs?.let { String.format("±%.1f ms", it) } ?: "—"
            "$off ($unc · ${if (t.clockDialedIn) "dialed in" else "${t.clockSamples} samples"})"
        } ?: "connecting…"

        Card(modifier = Modifier.fillMaxWidth()) {
            Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text("Audio route: ${hardwareMetrics.route}", style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
                Text("AudioTrack latency: ${hardwareMetrics.measuredLatencyMs} ms (${hardwareMetrics.latencySource})", style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
                Text("Display refresh: $displayHz Hz · Underruns: ${hardwareMetrics.underrunCount}", style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                Text("Kernel clock: $clockSummary", style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                if (telemetry != null) {
                    Text(
                        "Cues: ${telemetry.cuesPlayed} played, ${telemetry.cuesDroppedLate} late · CAS: ${telemetry.casHits} hit / ${telemetry.casMisses} miss · Engrave: ${telemetry.lastAbcEngraveMs} ms",
                        style = MaterialTheme.typography.bodySmall,
                        fontFamily = FontFamily.Monospace,
                    )
                }
            }
        }

        Column {
            Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                Text("Per-route manual A/V nudge (${hardwareMetrics.route})", style = MaterialTheme.typography.labelLarge)
                Text(
                    text = "${if (manualNudgeMs >= 0) "+" else ""}${manualNudgeMs} ms",
                    style = MaterialTheme.typography.labelLarge,
                    fontFamily = FontFamily.Monospace,
                )
            }
            Slider(
                value = manualNudgeMs.toFloat(),
                onValueChange = { raw ->
                    val stepped = (raw / 5f).roundToInt() * 5L
                    onManualNudgeChange(stepped.coerceIn(-120L, 120L))
                },
                valueRange = -120f..120f,
            )
            Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                Text("← Visual earlier", style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                TextButton(onClick = { onManualNudgeChange(0L) }) { Text("Reset 0 ms") }
                Text("Visual later →", style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }

        Row(
            modifier = Modifier.fillMaxWidth().padding(bottom = 16.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            FilledTonalButton(onClick = onCopyTelemetry, modifier = Modifier.weight(1f)) {
                Icon(Icons.Default.ContentCopy, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(6.dp))
                Text("Copy telemetry JSON")
            }
            OutlinedButton(onClick = onRefreshTelemetry) {
                Text("Refresh")
            }
        }
    }
}

@Preview(name = "Music Stand Tablet Landscape", widthDp = 1200, heightDp = 760)
@Composable
private fun StandScreenTabletPreview() {
    KaijutsuTheme {
        StandScreen(
            contextLabel = "jam-anime-ost",
            connectionSummary = "Connected (ann)",
            turnInFlight = false,
            blocks = emptyList(),
            asks = emptyList(),
            draftText = "",
            partialText = "",
            draftPhase = DraftPhaseUi.Idle,
            speakerEnabled = false,
            audioMonitorEnabled = true,
            isSpeaking = false,
            isAudioPlaying = false,
            loadingAudioHash = null,
            beatSnapshot = MobileBeatSnapshot(active = true, beat = 16.0, tempoBps = 128.0 / 60.0, bpm = 128.0),
            beatAnchoredMonoMs = 0L,
            hardwareMetrics = AudioHardwareMetrics(route = "speaker", measuredLatencyMs = 38L, latencySource = "audio_timestamp"),
            displayHz = 60,
            manualNudgeMs = 0L,
            standTelemetry = null,
            onExitStand = {},
            onOpenContexts = {},
            onDraftTextChange = {},
            onStartListening = {},
            onFinishListening = {},
            onDiscardDraft = {},
            onSendDraft = {},
            onToggleSpeaker = {},
            onToggleAudioMonitor = {},
            onStopAllAudio = {},
            onInterruptModelTurn = {},
            onPlayAudioClip = {},
            onAllowAskOnce = {},
            onDenyAsk = { _, _ -> },
            onMeasureAbcSystems = { _, _, _, _ -> Result.failure(IllegalStateException("preview")) },
            onLoadAbcSystemBitmap = { _, _, _, _, _ -> Result.failure(IllegalStateException("preview")) },
            onLoadVisualBitmap = { _, _ -> Result.failure(IllegalStateException("preview")) },
        )
    }
}
