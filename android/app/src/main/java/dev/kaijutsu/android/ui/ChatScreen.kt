package dev.kaijutsu.android.ui

import android.graphics.Bitmap
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.automirrored.filled.VolumeOff
import androidx.compose.material.icons.automirrored.filled.VolumeUp
import androidx.compose.material.icons.filled.ArrowDownward
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.FiberManualRecord
import androidx.compose.material.icons.filled.Mic
import androidx.compose.material.icons.filled.OpenInFull
import androidx.compose.material.icons.filled.PhotoLibrary
import androidx.compose.material.icons.filled.Piano
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Stop
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ElevatedCard
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedIconButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SmallFloatingActionButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.em
import dev.kaijutsu.android.core.ChatScrollAnchor
import dev.kaijutsu.android.core.DraftPhaseUi
import dev.kaijutsu.android.core.ImageAttachmentState
import dev.kaijutsu.android.core.MobileAudioRef
import dev.kaijutsu.android.core.MobileBlock
import dev.kaijutsu.android.core.MobileSpan
import dev.kaijutsu.android.core.MobileVisual
import dev.kaijutsu.android.core.ReadingPositionMath
import dev.kaijutsu.android.core.RotatedSuccessor
import dev.kaijutsu.android.midi.MidiMonitorState
import dev.kaijutsu.android.speech.ClipCaptureState
import dev.kaijutsu.android.speech.PlaybackProgress
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch

/**
 * Primary "Within earshot" Chat & Speech screen.
 *
 * Designed to answer three questions with words and shape (not color alone),
 * usable one-handed or lying flat on a piano:
 * 1. Who can hear me? (destination context + device identity in the header)
 * 2. Is the mic open? (explicit Listening / Finish control; defaults closed)
 * 3. Did it land? (Listening -> Transcribing -> Draft -> Sending -> Sent / OutcomeUnknown)
 */
@Composable
fun ChatScreen(
    contextId: String? = null,
    contextLabel: String,
    connectionSummary: String,
    deviceIdentity: String?,
    turnInFlight: Boolean,
    blocks: List<MobileBlock>,
    initialScrollAnchor: ChatScrollAnchor? = null,
    onSaveScrollAnchor: (String, ChatScrollAnchor) -> Unit = { _, _ -> },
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
    loadingAudioHash: String? = null,
    showContextSwitcher: Boolean = true,
    immersiveReading: Boolean = false,
    composeFullscreen: Boolean = false,
    onRequestExpandCompose: () -> Unit = {},
    onExitComposeToRead: () -> Unit = {},
    onExitImmersive: () -> Unit = {},
    onOpenContextSwitcher: () -> Unit,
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
    onPlayAudioClip: (MobileAudioRef) -> Unit = {},
    onLoadVisualBitmap: suspend (MobileVisual, Int) -> Result<Bitmap> = { _, _ ->
        Result.failure(IllegalStateException("media loader unavailable"))
    },
    onOpenChartInStand: (String) -> Unit = {},
    onInterruptModelTurn: () -> Unit,
    modifier: Modifier = Modifier,
) {
    var fullscreenVisual by remember { mutableStateOf<MobileVisual?>(null) }
    val keyboardController = LocalSoftwareKeyboardController.current
    val focusManager = LocalFocusManager.current
    val composeFocusRequester = remember { FocusRequester() }

    // Hoist TextFieldValue above the normal/fullscreen compose branches so both
    // text and cursor/selection survive toggling between reading and editing.
    var draftFieldValue by remember(contextId) {
        mutableStateOf(
            TextFieldValue(
                text = draftText,
                selection = TextRange(draftText.length),
            ),
        )
    }
    LaunchedEffect(draftText) {
        if (draftText != draftFieldValue.text) {
            val prevText = draftFieldValue.text
            val prevSel = draftFieldValue.selection
            val nextSel = if (draftText.length > prevText.length && prevSel.collapsed && prevSel.end == prevText.length) {
                // STT final or share appended at the end — advance caret cleanly.
                TextRange(draftText.length)
            } else {
                TextRange(
                    prevSel.start.coerceIn(0, draftText.length),
                    prevSel.end.coerceIn(0, draftText.length),
                )
            }
            draftFieldValue = TextFieldValue(text = draftText, selection = nextSel)
        }
    }

    val handleDraftValueChange: (TextFieldValue) -> Unit = { next ->
        val textChanged = next.text != draftFieldValue.text
        draftFieldValue = next
        if (textChanged) {
            onDraftTextChange(next.text)
        }
    }

    LaunchedEffect(composeFullscreen) {
        if (composeFullscreen) {
            composeFocusRequester.requestFocus()
        }
    }

    fullscreenVisual?.let { visual ->
        FullscreenMediaDialog(
            visual = visual,
            onLoadBitmap = onLoadVisualBitmap,
            onDismiss = { fullscreenVisual = null },
        )
    }

    // Hoist transcript scroll state above the composeFullscreen toggle so reading
    // position survives jumping between Read and fullscreen Compose.
    val listState = rememberLazyListState()
    val coroutineScope = rememberCoroutineScope()
    val latestBlocks by rememberUpdatedState(blocks)
    val latestAnchor by rememberUpdatedState(initialScrollAnchor)
    val latestSaveAnchor by rememberUpdatedState(onSaveScrollAnchor)

    var restoredForContextKey by remember { mutableStateOf<String?>(null) }
    var lastSeenTailId by remember(contextId) { mutableStateOf<String?>(null) }
    var hasUnreadBelow by remember(contextId) { mutableStateOf(false) }

    val isNearBottom by remember {
        derivedStateOf {
            val visible = listState.layoutInfo.visibleItemsInfo
            val lastVisible = visible.lastOrNull()?.index
            ReadingPositionMath.isNearBottom(lastVisible, latestBlocks.size)
        }
    }

    // Instant snap when entering a context (or once cached/live blocks first populate).
    val restoreKey = if (blocks.isEmpty()) null else (contextId ?: "__default__")
    LaunchedEffect(restoreKey) {
        if (restoreKey == null || restoredForContextKey == restoreKey) return@LaunchedEffect
        val target = ReadingPositionMath.resolveChatScrollTarget(latestBlocks, latestAnchor)
        if (target != null) {
            listState.scrollToItem(target.first, target.second)
        }
        restoredForContextKey = restoreKey
        lastSeenTailId = latestBlocks.lastOrNull()?.id
        hasUnreadBelow = false
    }

    // Follow new blocks ONLY when already at the bottom; never yank a user reading history.
    val tailId = blocks.lastOrNull()?.id
    LaunchedEffect(tailId) {
        val prevTail = lastSeenTailId
        if (tailId == null || restoredForContextKey != restoreKey) return@LaunchedEffect
        if (prevTail != null && prevTail != tailId) {
            if (isNearBottom) {
                listState.animateScrollToItem(blocks.lastIndex)
                hasUnreadBelow = false
            } else {
                hasUnreadBelow = true
            }
        }
        lastSeenTailId = tailId
    }

    // Persist settled reading anchor by stable block ID.
    LaunchedEffect(contextId, listState) {
        val ctx = contextId ?: return@LaunchedEffect
        snapshotFlow {
            Triple(
                listState.isScrollInProgress,
                listState.firstVisibleItemIndex,
                listState.firstVisibleItemScrollOffset,
            )
        }
            .distinctUntilChanged()
            .collect { (scrolling, firstIdx, offsetPx) ->
                if (scrolling) return@collect
                if (restoredForContextKey != ctx) return@collect
                val curBlocks = latestBlocks
                if (curBlocks.isEmpty()) return@collect
                val lastVisible = listState.layoutInfo.visibleItemsInfo.lastOrNull()?.index
                val atBottom = ReadingPositionMath.isNearBottom(lastVisible, curBlocks.size)
                if (atBottom) {
                    hasUnreadBelow = false
                }
                val anchorBlockId = curBlocks.getOrNull(firstIdx)?.id
                latestSaveAnchor(
                    ctx,
                    ChatScrollAnchor(
                        blockId = anchorBlockId,
                        offsetPx = offsetPx,
                        atBottom = atBottom,
                    ),
                )
            }
    }

    Column(modifier = modifier.fillMaxSize()) {
        // Header: compact Read bar during fullscreen compose, normal header otherwise.
        if (composeFullscreen) {
            Surface(tonalElevation = 2.dp, modifier = Modifier.fillMaxWidth()) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 12.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    FilledTonalButton(
                        onClick = {
                            keyboardController?.hide()
                            focusManager.clearFocus()
                            onExitComposeToRead()
                        },
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                    ) {
                        Icon(
                            imageVector = Icons.AutoMirrored.Filled.ArrowBack,
                            contentDescription = null,
                            modifier = Modifier.size(18.dp),
                        )
                        Spacer(Modifier.width(4.dp))
                        Text("Read", maxLines = 1, softWrap = false)
                    }
                    Text(
                        text = contextLabel.ifBlank { "Draft" },
                        style = MaterialTheme.typography.titleMedium,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    if (draftFieldValue.text.isNotEmpty() && activeDraftStatusLabel(draftPhase) == null) {
                        Text(
                            text = "${draftFieldValue.text.length}",
                            style = MaterialTheme.typography.labelMedium,
                            fontFamily = FontFamily.Monospace,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
        } else if (!immersiveReading) {
            Surface(tonalElevation = 2.dp, modifier = Modifier.fillMaxWidth()) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            Text(
                                text = contextLabel.ifBlank { "No context selected" },
                                style = MaterialTheme.typography.titleLarge,
                                fontWeight = FontWeight.SemiBold,
                            )
                            if (showContextSwitcher) {
                                Spacer(Modifier.width(8.dp))
                                AssistChip(
                                    onClick = onOpenContextSwitcher,
                                    label = { Text("Switch") },
                                )
                            }
                        }
                        Text(
                            text = buildString {
                                append(connectionSummary)
                                if (!deviceIdentity.isNullOrBlank()) {
                                    append(" · ")
                                    append(deviceIdentity)
                                }
                            },
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }

                    // Separate controls: Stop local playback vs Interrupt remote model turn
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (isSpeaking) {
                            FilledTonalButton(
                                onClick = onStopSpeaking,
                                modifier = Modifier.semantics {
                                    contentDescription = "Stop speaking aloud"
                                },
                            ) {
                                Icon(Icons.Default.Stop, contentDescription = null, modifier = Modifier.size(18.dp))
                                Spacer(Modifier.width(4.dp))
                                Text("Quiet")
                            }
                        }
                        if (turnInFlight) {
                            OutlinedButton(
                                onClick = onInterruptModelTurn,
                                colors = ButtonDefaults.outlinedButtonColors(
                                    contentColor = MaterialTheme.colorScheme.error,
                                ),
                            ) {
                                Text("Interrupt turn")
                            }
                        }
                    }
                }
            }
        }

        if (!composeFullscreen) {
        Box(
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth(),
        ) {
            LazyColumn(
                state = listState,
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(
                    start = 16.dp,
                    end = 16.dp,
                    top = if (immersiveReading) 40.dp else 16.dp,
                    bottom = if (immersiveReading) 40.dp else 16.dp,
                ),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                if (blocks.isEmpty()) {
                    item {
                        Text(
                            text = "No messages loaded yet. Connect to your server or switch contexts.",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(vertical = 24.dp),
                        )
                    }
                } else {
                    items(blocks, key = { it.id }) { block ->
                        TranscriptBlockCard(
                            block = block,
                            loadingAudioHash = loadingAudioHash,
                            onToggleFold = { onToggleBlockFold(block.id) },
                            onPlayAudioClip = onPlayAudioClip,
                            onLoadVisualBitmap = onLoadVisualBitmap,
                            onOpenFullscreenVisual = { fullscreenVisual = it },
                            onOpenChartInStand = onOpenChartInStand,
                        )
                    }
                }
            }

            // Floating snap-to-latest control whenever scrolled up reading history.
            if (!isNearBottom && blocks.isNotEmpty()) {
                if (hasUnreadBelow) {
                    FilledTonalButton(
                        onClick = {
                            coroutineScope.launch {
                                listState.scrollToItem(blocks.lastIndex)
                                hasUnreadBelow = false
                            }
                        },
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        modifier = Modifier
                            .align(Alignment.BottomEnd)
                            .padding(end = 16.dp, bottom = if (immersiveReading) 52.dp else 12.dp),
                    ) {
                        Icon(Icons.Default.ArrowDownward, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("New", maxLines = 1)
                    }
                } else {
                    SmallFloatingActionButton(
                        onClick = {
                            coroutineScope.launch {
                                listState.scrollToItem(blocks.lastIndex)
                                hasUnreadBelow = false
                            }
                        },
                        modifier = Modifier
                            .align(Alignment.BottomEnd)
                            .padding(end = 16.dp, bottom = if (immersiveReading) 52.dp else 12.dp),
                    ) {
                        Icon(Icons.Default.ArrowDownward, contentDescription = "Jump to latest")
                    }
                }
            }

            // In full-screen reading mode, tapping the top or bottom edge strip restores header + composer.
            if (immersiveReading) {
                if (detectedRotation != null) {
                    RotationFollowBanner(
                        rotation = detectedRotation,
                        hasDraft = draftText.isNotBlank() || partialText.isNotBlank(),
                        onFollow = onFollowRotatedSuccessor,
                        onDismiss = onDismissRotatedNotice,
                        modifier = Modifier
                            .align(Alignment.BottomCenter)
                            .padding(start = 16.dp, end = 16.dp, bottom = 44.dp),
                    )
                }
                Box(
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .fillMaxWidth()
                        .height(44.dp)
                        .semantics { contentDescription = "Show conversation header and controls" }
                        .clickable(
                            interactionSource = remember { MutableInteractionSource() },
                            indication = null,
                            onClick = onExitImmersive,
                        ),
                    contentAlignment = Alignment.TopCenter,
                ) {
                    Box(
                        modifier = Modifier
                            .padding(top = 10.dp)
                            .width(40.dp)
                            .height(4.dp)
                            .background(
                                color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.35f),
                                shape = RoundedCornerShape(2.dp),
                            ),
                    )
                }
                Box(
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .fillMaxWidth()
                        .height(44.dp)
                        .semantics { contentDescription = "Show conversation controls" }
                        .clickable(
                            interactionSource = remember { MutableInteractionSource() },
                            indication = null,
                            onClick = onExitImmersive,
                        ),
                    contentAlignment = Alignment.BottomCenter,
                ) {
                    Box(
                        modifier = Modifier
                            .padding(bottom = 10.dp)
                            .width(40.dp)
                            .height(4.dp)
                            .background(
                                color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.35f),
                                shape = RoundedCornerShape(2.dp),
                            ),
                    )
                }
            }
        }
        } // end if (!composeFullscreen)

        if (!immersiveReading) {
            if (!composeFullscreen) {
                HorizontalDivider()
            }

            // Local-only draft + speech control deck (anchored at bottom for piano/one-hand reach;
            // expands in-place to fill the screen above the keyboard without dropping focus or caret).
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .then(if (composeFullscreen) Modifier.weight(1f) else Modifier)
                    .padding(horizontal = 12.dp, vertical = 8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                DraftStatusBanners(
                    draftPhase = draftPhase,
                    detectedRotation = detectedRotation,
                    hasDraft = draftText.isNotBlank() || partialText.isNotBlank(),
                    onReconcilePending = onReconcilePending,
                    onConfirmRotatedSuccessor = onConfirmRotatedSuccessor,
                    onFollowRotatedSuccessor = onFollowRotatedSuccessor,
                    onDismissRotatedNotice = onDismissRotatedNotice,
                )

                // Show phase text only while actively listening, transcribing, sending, or sent.
                // Idle ("Mic closed") and Speaker state live as compact icons below the input box.
                val activeStatus = activeDraftStatusLabel(draftPhase)
                if (activeStatus != null) {
                    Text(
                        text = activeStatus,
                        style = MaterialTheme.typography.labelMedium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        color = if (draftPhase is DraftPhaseUi.Listening) {
                            MaterialTheme.colorScheme.primary
                        } else {
                            MaterialTheme.colorScheme.onSurfaceVariant
                        },
                    )
                }

                // Explicit gallery photo attachment strip (downscaled JPEG, EXIF stripped).
                if (imageState.staged != null) {
                    ImageClipStrip(
                        imageState = imageState,
                        destinationLabel = clipDestinationLabel.ifBlank { contextLabel },
                        hasCaption = draftText.isNotBlank(),
                        onDiscard = onDiscardImage,
                        onSaveOnly = onSaveImageOnly,
                        onSend = onSendImage,
                    )
                }

                // Explicit USB MIDI rolling-buffer strip (shown when a MIDI clip is captured).
                if (midiState.stagedClip != null) {
                    MidiClipStrip(
                        midiState = midiState,
                        destinationLabel = clipDestinationLabel.ifBlank { contextLabel },
                        hasCaption = draftText.isNotBlank(),
                        onResliceWindow = onCaptureMidiWindow,
                        onDiscard = onDiscardMidiClip,
                        onSaveOnly = onSaveMidiClipOnly,
                        onSend = onSendMidiClip,
                    )
                } else if (midiState.connectedDeviceName != null) {
                    // Subtle USB MIDI pill only when a keyboard (e.g. RD-2000) is plugged in.
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        AssistChip(
                            onClick = { onCaptureMidiWindow(30) },
                            enabled = midiState.bufferedNoteCount > 0,
                            leadingIcon = {
                                Icon(Icons.Default.Piano, contentDescription = null, modifier = Modifier.size(16.dp))
                            },
                            label = {
                                val notePart = midiState.lastNoteName?.let { " · $it" } ?: ""
                                val susPart = if (midiState.sustainDown) " · Sus" else ""
                                val countPart = if (midiState.bufferedNoteCount > 0) " (${midiState.bufferedNoteCount}n · Capture 30s)" else " · ready"
                                Text(
                                    text = "${midiState.connectedDeviceName}$notePart$susPart$countPart",
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            },
                        )
                    }
                }

                // Explicit Record Clip strip (live meter or spectral timeline + preview/save/send).
                if (clipState !is ClipCaptureState.Idle) {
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

                // Provisional partial words render in place without scrolling transcript.
                if (partialText.isNotBlank()) {
                    Text(
                        text = partialText,
                        style = MaterialTheme.typography.bodyLarge,
                        color = MaterialTheme.colorScheme.primary,
                    )
                }

                OutlinedTextField(
                    value = draftFieldValue,
                    onValueChange = handleDraftValueChange,
                    modifier = Modifier
                        .fillMaxWidth()
                        .then(if (composeFullscreen) Modifier.weight(1f) else Modifier)
                        .focusRequester(composeFocusRequester),
                    placeholder = { Text("Dictate or type a local draft…") },
                    trailingIcon = if (!composeFullscreen) {
                        {
                            IconButton(onClick = onRequestExpandCompose) {
                                Icon(
                                    imageVector = Icons.Default.OpenInFull,
                                    contentDescription = "Expand compose editor",
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        }
                    } else {
                        null
                    },
                    minLines = 1,
                    maxLines = if (composeFullscreen) Int.MAX_VALUE else 4,
                )

                ComposeActionRow(
                    draftText = draftText,
                    partialText = partialText,
                    draftPhase = draftPhase,
                    clipState = clipState,
                    speakerEnabled = speakerEnabled,
                    onToggleSpeaker = onToggleSpeaker,
                    onDiscardDraft = onDiscardDraft,
                    onStartListening = onStartListening,
                    onFinishListening = onFinishListening,
                    onStartClipRecording = onStartClipRecording,
                    onStopClipRecording = onStopClipRecording,
                    onPickImage = onPickImage,
                    imageUploading = !imageState.uploadingLabel.isNullOrBlank(),
                    onSendDraft = {
                        if (composeFullscreen) {
                            keyboardController?.hide()
                            focusManager.clearFocus()
                            onExitComposeToRead()
                        }
                        onSendDraft()
                    },
                )
            }
        }
    }
}

@Composable
private fun TranscriptBlockCard(
    block: MobileBlock,
    loadingAudioHash: String?,
    onToggleFold: () -> Unit,
    onPlayAudioClip: (MobileAudioRef) -> Unit,
    onLoadVisualBitmap: suspend (MobileVisual, Int) -> Result<Bitmap>,
    onOpenFullscreenVisual: (MobileVisual) -> Unit,
    onOpenChartInStand: (String) -> Unit,
) {
    if (block.collapsed && block.canFold) {
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            AssistChip(
                onClick = onToggleFold,
                label = {
                    Text(
                        text = block.foldSummary ?: "${block.kind} (tap to expand)",
                        style = MaterialTheme.typography.labelMedium,
                    )
                },
            )
            if (block.audioClips.isNotEmpty()) {
                AudioClipChipRow(
                    clips = block.audioClips,
                    loadingAudioHash = loadingAudioHash,
                    onPlayAudioClip = onPlayAudioClip,
                )
            }
        }
        return
    }

    val container = when (block.tone) {
        "user" -> MaterialTheme.colorScheme.primaryContainer
        "assistant" -> MaterialTheme.colorScheme.surfaceContainerLow
        "tool_error", "error_severity", "error_fatal" -> MaterialTheme.colorScheme.errorContainer
        "drift_push", "drift_pull", "drift_merge", "notification" -> MaterialTheme.colorScheme.secondaryContainer
        else -> MaterialTheme.colorScheme.surfaceContainer
    }

    ElevatedCard(
        colors = CardDefaults.elevatedCardColors(containerColor = container),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(modifier = Modifier.padding(12.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = buildString {
                        append(block.role)
                        append(" · ")
                        append(block.kind)
                        if (!block.inputSource.isNullOrBlank()) {
                            append(" · ")
                            append(block.inputSource)
                        }
                    },
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                if (block.canFold) {
                    IconButton(onClick = onToggleFold, modifier = Modifier.size(28.dp)) {
                        Text("–", style = MaterialTheme.typography.labelLarge)
                    }
                }
            }
            Spacer(Modifier.height(4.dp))
            val trimmedBody = block.text.trim()
            val suppressRawText = block.visuals.isNotEmpty() && (
                (block.visuals.any { it.kind == "cas_image" } && trimmedBody.length == 32) ||
                    (block.visuals.any { it.kind == "svg" } && trimmedBody.startsWith("<svg") && trimmedBody.endsWith("</svg>")) ||
                    (block.visuals.size == 1 && block.visuals[0].kind == "abc_score" && block.visuals[0].source?.trim() == trimmedBody)
                )

            if (!suppressRawText) {
                if (block.spans.isNotEmpty()) {
                    val codeBg = MaterialTheme.colorScheme.surfaceContainerHighest
                    val headingColor = MaterialTheme.colorScheme.primary
                    val codeColor = MaterialTheme.colorScheme.tertiary
                    val annotated = remember(block.spans, codeBg, headingColor, codeColor) {
                        buildMarkdownAnnotatedString(block.spans, codeBg, headingColor, codeColor)
                    }
                    Text(
                        text = annotated,
                        style = MaterialTheme.typography.bodyLarge,
                    )
                } else {
                    Text(
                        text = block.text,
                        style = MaterialTheme.typography.bodyLarge,
                        fontFamily = if (block.kind == "tool_call" || block.kind == "tool_result") {
                            FontFamily.Monospace
                        } else {
                            FontFamily.Default
                        },
                    )
                }
            }
            if (block.visuals.isNotEmpty()) {
                if (!suppressRawText) {
                    Spacer(Modifier.height(8.dp))
                }
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    block.visuals.forEachIndexed { idx, visual ->
                        InlineVisualCard(
                            visual = visual,
                            onLoadBitmap = onLoadVisualBitmap,
                            onOpenFullscreen = onOpenFullscreenVisual,
                            onOpenInStand = if (visual.kind == "abc_score") {
                                { onOpenChartInStand("${block.id}:$idx") }
                            } else {
                                null
                            },
                            onPlayAudioClip = onPlayAudioClip,
                        )
                    }
                }
            }
            if (block.audioClips.isNotEmpty()) {
                Spacer(Modifier.height(8.dp))
                AudioClipChipRow(
                    clips = block.audioClips,
                    loadingAudioHash = loadingAudioHash,
                    onPlayAudioClip = onPlayAudioClip,
                )
            }
        }
    }
}

@Composable
private fun AudioClipChipRow(
    clips: List<MobileAudioRef>,
    loadingAudioHash: String?,
    onPlayAudioClip: (MobileAudioRef) -> Unit,
) {
    Row(
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        clips.forEach { clip ->
            val loading = loadingAudioHash == clip.hash
            AssistChip(
                onClick = { onPlayAudioClip(clip) },
                enabled = !loading,
                leadingIcon = {
                    Icon(
                        imageVector = Icons.Default.PlayArrow,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp),
                    )
                },
                label = {
                    Text(
                        text = if (loading) "Loading…" else clip.label,
                        maxLines = 1,
                        softWrap = false,
                    )
                },
            )
        }
    }
}

@Composable
private fun RotationFollowBanner(
    rotation: RotatedSuccessor,
    hasDraft: Boolean,
    onFollow: () -> Unit,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val headline = if (rotation.oldLabel == rotation.successorLabel) {
        "${rotation.oldLabel} rotated"
    } else {
        "${rotation.oldLabel} → ${rotation.successorLabel}"
    }
    val subtitle = if (hasDraft) {
        "Draft stays here until you switch"
    } else {
        "New context ready · tap to switch"
    }
    Surface(
        onClick = onFollow,
        shape = RoundedCornerShape(14.dp),
        color = MaterialTheme.colorScheme.secondaryContainer,
        tonalElevation = 4.dp,
        shadowElevation = 2.dp,
        modifier = modifier,
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(start = 12.dp, top = 8.dp, bottom = 8.dp, end = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(
                imageVector = Icons.Default.Refresh,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.onSecondaryContainer,
                modifier = Modifier.size(18.dp),
            )
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = headline,
                    style = MaterialTheme.typography.labelLarge,
                    fontWeight = FontWeight.SemiBold,
                    color = MaterialTheme.colorScheme.onSecondaryContainer,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSecondaryContainer.copy(alpha = 0.85f),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Button(
                onClick = onFollow,
                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
            ) {
                Text(
                    text = if (hasDraft) "Move draft" else "Switch",
                    maxLines = 1,
                    softWrap = false,
                )
            }
            IconButton(
                onClick = onDismiss,
                modifier = Modifier.size(36.dp),
            ) {
                Icon(
                    imageVector = Icons.Default.Close,
                    contentDescription = "Dismiss rotation notice",
                    tint = MaterialTheme.colorScheme.onSecondaryContainer,
                    modifier = Modifier.size(18.dp),
                )
            }
        }
    }
}

private fun buildMarkdownAnnotatedString(
    spans: List<MobileSpan>,
    codeBg: androidx.compose.ui.graphics.Color,
    headingColor: androidx.compose.ui.graphics.Color,
    codeColor: androidx.compose.ui.graphics.Color,
) = buildAnnotatedString {
    spans.forEach { span ->
        val style = SpanStyle(
            fontWeight = if (span.bold || span.headingLevel != null) FontWeight.SemiBold else null,
            fontStyle = if (span.italic) FontStyle.Italic else null,
            textDecoration = if (span.strikethrough) TextDecoration.LineThrough else null,
            fontFamily = if (span.code || span.codeBlock || span.table) FontFamily.Monospace else null,
            fontSize = when {
                span.headingLevel == 1 -> 1.25.em
                span.headingLevel == 2 -> 1.15.em
                span.headingLevel != null -> 1.08.em
                span.table -> 0.85.em
                span.codeBlock -> 0.90.em
                span.code -> 0.92.em
                else -> androidx.compose.ui.unit.TextUnit.Unspecified
            },
            color = when {
                span.headingLevel != null -> headingColor
                span.code -> codeColor
                else -> androidx.compose.ui.graphics.Color.Unspecified
            },
            background = if (span.code && !span.codeBlock) codeBg else androidx.compose.ui.graphics.Color.Unspecified,
        )
        withStyle(style) {
            append(span.text)
        }
    }
}

@Composable
private fun DraftStatusBanners(
    draftPhase: DraftPhaseUi,
    detectedRotation: RotatedSuccessor?,
    hasDraft: Boolean,
    onReconcilePending: (String) -> Unit,
    onConfirmRotatedSuccessor: () -> Unit,
    onFollowRotatedSuccessor: () -> Unit,
    onDismissRotatedNotice: () -> Unit,
) {
    when (draftPhase) {
        is DraftPhaseUi.OutcomeUnknown -> {
            Card(
                colors = CardDefaults.cardColors(
                    containerColor = MaterialTheme.colorScheme.errorContainer,
                ),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Row(
                    modifier = Modifier.padding(12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = "Outcome unknown: ${draftPhase.reason}",
                        style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.weight(1f),
                    )
                    Spacer(Modifier.width(8.dp))
                    Button(onClick = { onReconcilePending(draftPhase.pendingId) }) {
                        Text("Check")
                    }
                }
            }
        }
        is DraftPhaseUi.DestinationRotated -> {
            Card(
                colors = CardDefaults.cardColors(
                    containerColor = MaterialTheme.colorScheme.tertiaryContainer,
                ),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Row(
                    modifier = Modifier.padding(12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = "Context rotated → ${draftPhase.successorLabel ?: "successor"}. Confirm destination before sending.",
                        style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.weight(1f),
                    )
                    Spacer(Modifier.width(8.dp))
                    Button(onClick = onConfirmRotatedSuccessor) {
                        Text("Use new")
                    }
                }
            }
        }
        else -> {
            if (detectedRotation != null) {
                RotationFollowBanner(
                    rotation = detectedRotation,
                    hasDraft = hasDraft,
                    onFollow = onFollowRotatedSuccessor,
                    onDismiss = onDismissRotatedNotice,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }
    }
}

@Composable
private fun ComposeActionRow(
    draftText: String,
    partialText: String,
    draftPhase: DraftPhaseUi,
    clipState: ClipCaptureState,
    speakerEnabled: Boolean,
    onToggleSpeaker: () -> Unit,
    onDiscardDraft: () -> Unit,
    onStartListening: () -> Unit,
    onFinishListening: () -> Unit,
    onStartClipRecording: () -> Unit,
    onStopClipRecording: () -> Unit,
    onPickImage: () -> Unit,
    imageUploading: Boolean,
    onSendDraft: () -> Unit,
) {
    // Large, flat-on-piano reachable controls: Speaker | Discard | Listen | Rec | Send.
    // On compact phones, drop button text so icons stay crisp on one row without wrapping.
    val canDiscard = draftText.isNotBlank() || partialText.isNotBlank() || draftPhase is DraftPhaseUi.Listening
    val isListening = draftPhase is DraftPhaseUi.Listening
    val isRecordingClip = clipState is ClipCaptureState.Recording
    val clipSending = clipState is ClipCaptureState.Sending
    val canSend = draftText.isNotBlank() &&
        draftPhase !is DraftPhaseUi.Sending &&
        draftPhase !is DraftPhaseUi.DestinationRotated &&
        draftPhase !is DraftPhaseUi.OutcomeUnknown

    BoxWithConstraints(modifier = Modifier.fillMaxWidth()) {
        val showButtonLabels = maxWidth >= 500.dp
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (speakerEnabled) {
                FilledTonalIconButton(
                    onClick = onToggleSpeaker,
                    modifier = Modifier.size(48.dp),
                ) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Filled.VolumeUp,
                        contentDescription = "Speaker on — tap to mute spoken replies",
                    )
                }
            } else {
                OutlinedIconButton(
                    onClick = onToggleSpeaker,
                    modifier = Modifier.size(48.dp),
                ) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Filled.VolumeOff,
                        contentDescription = "Speaker off — tap to speak new replies aloud",
                    )
                }
            }

            if (showButtonLabels) {
                OutlinedButton(
                    onClick = onDiscardDraft,
                    enabled = canDiscard,
                ) {
                    Icon(Icons.Default.Close, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("Discard", maxLines = 1, softWrap = false)
                }
            } else {
                OutlinedIconButton(
                    onClick = onDiscardDraft,
                    enabled = canDiscard,
                    modifier = Modifier.size(48.dp),
                ) {
                    Icon(Icons.Default.Close, contentDescription = "Discard draft")
                }
            }

            if (isListening) {
                Button(
                    onClick = onFinishListening,
                    modifier = Modifier
                        .weight(1f)
                        .height(48.dp),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                    ),
                ) {
                    Icon(Icons.Default.Stop, contentDescription = if (showButtonLabels) null else "Finish listening (mic open)")
                    if (showButtonLabels) {
                        Spacer(Modifier.width(6.dp))
                        Text("Finish", maxLines = 1, softWrap = false)
                    }
                }
            } else {
                FilledTonalButton(
                    onClick = onStartListening,
                    enabled = !isRecordingClip && !clipSending,
                    modifier = Modifier
                        .weight(1f)
                        .height(48.dp),
                ) {
                    Icon(Icons.Default.Mic, contentDescription = if (showButtonLabels) null else "Mic closed — tap to listen")
                    if (showButtonLabels) {
                        Spacer(Modifier.width(6.dp))
                        Text("Listen", maxLines = 1, softWrap = false)
                    }
                }
            }

            // Explicit Record Clip control (separate from STT Listen).
            if (isRecordingClip) {
                Button(
                    onClick = onStopClipRecording,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.error,
                    ),
                    modifier = Modifier.height(48.dp),
                    contentPadding = PaddingValues(horizontal = if (showButtonLabels) 14.dp else 12.dp),
                ) {
                    Icon(Icons.Default.Stop, contentDescription = if (showButtonLabels) null else "Stop recording clip")
                    if (showButtonLabels) {
                        Spacer(Modifier.width(6.dp))
                        Text("Stop clip", maxLines = 1, softWrap = false)
                    }
                }
            } else if (showButtonLabels) {
                OutlinedButton(
                    onClick = onStartClipRecording,
                    enabled = !clipSending,
                    modifier = Modifier.height(48.dp),
                    contentPadding = PaddingValues(horizontal = 14.dp),
                ) {
                    Icon(
                        imageVector = Icons.Default.FiberManualRecord,
                        contentDescription = null,
                        tint = MaterialTheme.colorScheme.error,
                        modifier = Modifier.size(18.dp),
                    )
                    Spacer(Modifier.width(6.dp))
                    Text("Rec", maxLines = 1, softWrap = false)
                }
            } else {
                OutlinedIconButton(
                    onClick = onStartClipRecording,
                    enabled = !clipSending,
                    modifier = Modifier.size(48.dp),
                ) {
                    Icon(
                        imageVector = Icons.Default.FiberManualRecord,
                        contentDescription = "Record audio clip",
                        tint = MaterialTheme.colorScheme.error,
                        modifier = Modifier.size(18.dp),
                    )
                }
            }

            OutlinedIconButton(
                onClick = onPickImage,
                enabled = !imageUploading && !clipSending,
                modifier = Modifier.size(48.dp),
            ) {
                Icon(
                    imageVector = Icons.Default.PhotoLibrary,
                    contentDescription = "Attach image from gallery",
                    modifier = Modifier.size(20.dp),
                )
            }

            if (showButtonLabels) {
                Button(
                    onClick = onSendDraft,
                    enabled = canSend,
                ) {
                    Icon(Icons.AutoMirrored.Filled.Send, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("Send", maxLines = 1, softWrap = false)
                }
            } else {
                FilledIconButton(
                    onClick = onSendDraft,
                    enabled = canSend,
                    modifier = Modifier.size(48.dp),
                ) {
                    Icon(Icons.AutoMirrored.Filled.Send, contentDescription = "Send message")
                }
            }
        }
    }
}

private fun activeDraftStatusLabel(phase: DraftPhaseUi): String? = when (phase) {
    DraftPhaseUi.Idle, DraftPhaseUi.Draft -> null
    is DraftPhaseUi.Listening -> "Listening · ${phase.elapsedSec}s (mic open)"
    is DraftPhaseUi.Transcribing -> "Transcribing… (mic closed)"
    is DraftPhaseUi.Sending -> "Sending to kernel…"
    is DraftPhaseUi.Sent -> "Sent ✓"
    is DraftPhaseUi.OutcomeUnknown -> "Outcome unknown · check before retrying"
    is DraftPhaseUi.DestinationRotated -> "Destination rotated · confirm before retrying"
}
