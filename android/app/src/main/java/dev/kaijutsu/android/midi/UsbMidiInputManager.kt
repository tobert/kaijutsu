package dev.kaijutsu.android.midi

import android.content.Context
import android.content.pm.PackageManager
import android.media.midi.MidiDevice
import android.media.midi.MidiDeviceInfo
import android.media.midi.MidiManager
import android.media.midi.MidiOutputPort
import android.media.midi.MidiReceiver
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** Live USB MIDI monitor & staged capture state exposed to Compose. */
data class MidiMonitorState(
    val supported: Boolean = false,
    val connectedDeviceName: String? = null,
    val bufferedNoteCount: Int = 0,
    val sustainDown: Boolean = false,
    val lastNoteName: String? = null,
    val stagedClip: CapturedMidiClip? = null,
    val uploadingLabel: String? = null,
)

/**
 * Class-compliant USB MIDI input monitor backed by [MidiManager] (MIDI 1.0 byte
 * streams + Android 13+ UMP) feeding a strictly-local RAM [MidiRollingHistory].
 *
 * Built for living-room keyboards like the Roland RD-2000 in `GENERIC` mode:
 * - Zero USB permissions prompt (`MidiManager` handles USB MIDI automatically).
 * - Leaves built-in tablet mic completely free for `Listen` and `Record Clip`.
 * - Zero disk or network traffic until explicit **Capture → Save / Send**.
 */
class UsbMidiInputManager(private val context: Context) {
    private val history = MidiRollingHistory(maxWindowMs = 120_000L)
    private val handler = Handler(Looper.getMainLooper())

    private val _state = MutableStateFlow(MidiMonitorState())
    val state: StateFlow<MidiMonitorState> = _state.asStateFlow()

    private var midiManager: MidiManager? = null
    private var openDeviceId: Int? = null
    private var openDevice: MidiDevice? = null
    private var openPort: MidiOutputPort? = null
    private var openDeviceName: String? = null
    private var activeIsUmp: Boolean = false
    private var runningStatus: Int = 0
    private var started: Boolean = false

    private val receiver = object : MidiReceiver() {
        override fun onSend(msg: ByteArray, offset: Int, count: Int, timestamp: Long) {
            val nowMs = SystemClock.elapsedRealtime()
            val parsed = if (activeIsUmp) {
                MidiCodec.parseUmpBytes(msg, offset, count, nowMs)
            } else {
                val (evs, nextRs) = MidiCodec.parseMidi1Bytes(msg, offset, count, nowMs, runningStatus)
                runningStatus = nextRs
                evs
            }
            if (parsed.isEmpty()) return
            for (ev in parsed) {
                history.append(ev)
            }
            val (noteCount, sustainDown, lastNote) = history.statusSnapshot(nowMs)
            val cur = _state.value
            if (cur.bufferedNoteCount != noteCount ||
                cur.sustainDown != sustainDown ||
                cur.lastNoteName != lastNote
            ) {
                _state.value = cur.copy(
                    bufferedNoteCount = noteCount,
                    sustainDown = sustainDown,
                    lastNoteName = lastNote,
                )
            }
        }
    }

    private val deviceCallback = object : MidiManager.DeviceCallback() {
        override fun onDeviceAdded(device: MidiDeviceInfo) {
            maybeAttachDevice(device)
        }

        override fun onDeviceRemoved(device: MidiDeviceInfo) {
            if (openDeviceId == device.id) {
                closeOpenDevice()
                scanAndAttachFirst()
            }
        }
    }

    fun start() {
        if (started) return
        val hasMidi = context.packageManager.hasSystemFeature(PackageManager.FEATURE_MIDI)
        if (!hasMidi) {
            _state.value = MidiMonitorState(supported = false)
            return
        }
        val mgr = context.getSystemService(Context.MIDI_SERVICE) as? MidiManager ?: return
        midiManager = mgr
        started = true
        _state.value = _state.value.copy(supported = true)

        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                mgr.registerDeviceCallback(
                    MidiManager.TRANSPORT_MIDI_BYTE_STREAM,
                    { r -> handler.post(r) },
                    deviceCallback,
                )
            } else {
                @Suppress("DEPRECATION")
                mgr.registerDeviceCallback(deviceCallback, handler)
            }
        }
        scanAndAttachFirst()
    }

    fun shutdown() {
        if (!started) return
        started = false
        runCatching { midiManager?.unregisterDeviceCallback(deviceCallback) }
        closeOpenDevice(recordDisconnectGap = false)
        history.clear()
        _state.value = MidiMonitorState(supported = _state.value.supported)
    }

    /** Explicitly capture the last [windowSec] seconds of played notes into RAM for review. */
    fun captureLastSeconds(windowSec: Int): CapturedMidiClip? {
        val devName = openDeviceName ?: "USB MIDI"
        val clip = history.captureWindow(devName, windowSec, SystemClock.elapsedRealtime())
        if (clip != null) {
            _state.value = _state.value.copy(stagedClip = clip, uploadingLabel = null)
        }
        return clip
    }

    fun discardStagedClip() {
        _state.value = _state.value.copy(stagedClip = null, uploadingLabel = null)
    }

    fun markUploading(label: String) {
        _state.value = _state.value.copy(uploadingLabel = label)
    }

    fun clearUploading() {
        _state.value = _state.value.copy(uploadingLabel = null)
    }

    private fun scanAndAttachFirst() {
        val mgr = midiManager ?: return
        val infos: Collection<MidiDeviceInfo> = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            mgr.getDevicesForTransport(MidiManager.TRANSPORT_MIDI_BYTE_STREAM)
        } else {
            @Suppress("DEPRECATION")
            mgr.devices.toList()
        }
        val candidate = infos.firstOrNull { it.outputPortCount > 0 && it.type == MidiDeviceInfo.TYPE_USB }
            ?: infos.firstOrNull { it.outputPortCount > 0 }
        if (candidate != null) {
            maybeAttachDevice(candidate)
        }
    }

    private fun maybeAttachDevice(info: MidiDeviceInfo) {
        if (info.outputPortCount <= 0) return
        if (openDeviceId == info.id) return
        // Prefer physical USB MIDI keyboards over virtual software endpoints.
        if (openDeviceId != null && info.type != MidiDeviceInfo.TYPE_USB) return

        val mgr = midiManager ?: return
        val props = info.properties
        val product = props.getString(MidiDeviceInfo.PROPERTY_PRODUCT)?.trim().orEmpty()
        val mfg = props.getString(MidiDeviceInfo.PROPERTY_MANUFACTURER)?.trim().orEmpty()
        val name = props.getString(MidiDeviceInfo.PROPERTY_NAME)?.trim().orEmpty()
        val displayName = when {
            product.isNotEmpty() -> if (mfg.isNotEmpty() && !product.startsWith(mfg, ignoreCase = true)) "$mfg $product" else product
            name.isNotEmpty() -> name
            else -> "USB MIDI"
        }

        mgr.openDevice(
            info,
            { device ->
                if (device == null || !started) return@openDevice
                closeOpenDevice()
                val port = device.openOutputPort(0)
                if (port == null) {
                    runCatching { device.close() }
                    return@openDevice
                }
                openDeviceId = info.id
                openDevice = device
                openPort = port
                openDeviceName = displayName
                activeIsUmp = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    info.defaultProtocol != MidiDeviceInfo.PROTOCOL_UNKNOWN
                } else {
                    false
                }
                runningStatus = 0
                port.connect(receiver)
                _state.value = _state.value.copy(connectedDeviceName = displayName)
            },
            handler,
        )
    }

    private fun closeOpenDevice(recordDisconnectGap: Boolean = true) {
        val wasOpen = openPort != null || openDevice != null
        runCatching { openPort?.disconnect(receiver) }
        runCatching { openPort?.close() }
        runCatching { openDevice?.close() }
        openPort = null
        openDevice = null
        openDeviceId = null
        openDeviceName = null
        runningStatus = 0
        if (wasOpen && recordDisconnectGap) {
            history.recordGap(SystemClock.elapsedRealtime(), "usb disconnected")
        }
        _state.value = _state.value.copy(
            connectedDeviceName = null,
            sustainDown = false,
            lastNoteName = null,
        )
    }
}
