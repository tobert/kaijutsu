package dev.kaijutsu.android.midi

import java.io.ByteArrayOutputStream

/** One timestamped MIDI channel voice event captured from an attached USB keyboard. */
data class MidiEvent(
    val timeMs: Long,
    val status: Int,
    val data1: Int,
    val data2: Int,
) {
    val command: Int get() = status and 0xF0
    val channel: Int get() = status and 0x0F
    val isNoteOn: Boolean get() = command == 0x90 && data2 > 0
    val isNoteOff: Boolean get() = command == 0x80 || (command == 0x90 && data2 == 0)
    val isSustainCc: Boolean get() = command == 0xB0 && data1 == 64
    val isPitchBend: Boolean get() = command == 0xE0
}

/** One resolved note bar for piano-roll rendering and musical summary. */
data class MidiNoteSpan(
    val pitch: Int,
    val velocity: Int,
    val startMs: Long,
    val endMs: Long,
    val channel: Int,
)

/** One sustain-pedal-down region (CC 64 >= 64) for the piano-roll sustain ribbon. */
data class MidiSustainSpan(
    val startMs: Long,
    val endMs: Long,
    val maxValue: Int,
)

/**
 * A locally captured slice from [MidiRollingHistory], held strictly in RAM
 * until the person explicitly taps **Save**, **Send**, or **Discard**.
 */
class CapturedMidiClip(
    val deviceName: String,
    val windowSec: Int,
    val durationMs: Long,
    val notes: List<MidiNoteSpan>,
    val sustainSpans: List<MidiSustainSpan>,
    val smfBytes: ByteArray,
    val summaryPrompt: String,
) {
    val noteCount: Int get() = notes.size
    val usedSustain: Boolean get() = sustainSpans.isNotEmpty()
    val sizeBytes: Int get() = smfBytes.size
}

/**
 * Pure-Kotlin MIDI 1.0 / UMP parser, pitch formatter, and Standard MIDI File
 * (Format 0, 480 PPQN @ 120 BPM) encoder. Zero Android dependencies so every
 * edge case is unit-tested on the JVM.
 */
object MidiCodec {
    private val NOTE_NAMES = arrayOf("C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B")

    /** Format MIDI note `0..127` as scientific pitch (`60` -> `"C4"`). */
    fun pitchName(pitch: Int): String {
        val clamped = pitch.coerceIn(0, 127)
        val octave = (clamped / 12) - 1
        return "${NOTE_NAMES[clamped % 12]}$octave"
    }

    /**
     * Parse raw MIDI 1.0 byte stream (supporting running status, Note On/Off,
     * Control Change, Pitch Bend, and ignoring System Real-Time clock bytes).
     */
    fun parseMidi1Bytes(
        data: ByteArray,
        offset: Int,
        count: Int,
        timeMs: Long,
        initialRunningStatus: Int = 0,
    ): Pair<List<MidiEvent>, Int> {
        val out = mutableListOf<MidiEvent>()
        var runningStatus = initialRunningStatus
        var i = offset
        val end = (offset + count).coerceAtMost(data.size)

        while (i < end) {
            val b = data[i].toInt() and 0xFF
            if (b >= 0xF8) {
                // System Real-Time (Active Sensing 0xFE, Clock 0xF8, etc.) — skip without clearing running status.
                i += 1
                continue
            }
            if (b >= 0xF0) {
                // SysEx / System Common clears running status.
                runningStatus = 0
                i += when (b) {
                    0xF1, 0xF3 -> 2
                    0xF2 -> 3
                    0xF0 -> {
                        var k = i + 1
                        while (k < end && (data[k].toInt() and 0xFF) != 0xF7) k += 1
                        (k - i) + 1
                    }
                    else -> 1
                }
                continue
            }
            val status: Int
            if ((b and 0x80) != 0) {
                status = b
                runningStatus = b
                i += 1
            } else {
                if (runningStatus == 0) {
                    i += 1
                    continue
                }
                status = runningStatus
            }

            val cmd = status and 0xF0
            val dataLen = when (cmd) {
                0xC0, 0xD0 -> 1 // Program Change / Channel Pressure
                0x80, 0x90, 0xA0, 0xB0, 0xE0 -> 2
                else -> 0
            }
            if (dataLen == 1) {
                if (i < end) {
                    val d1 = data[i].toInt() and 0x7F
                    out.add(MidiEvent(timeMs, status, d1, 0))
                    i += 1
                }
            } else if (dataLen == 2) {
                if (i + 1 < end) {
                    val d1 = data[i].toInt() and 0x7F
                    val d2 = data[i + 1].toInt() and 0x7F
                    out.add(MidiEvent(timeMs, status, d1, d2))
                    i += 2
                } else {
                    break
                }
            }
        }
        return out to runningStatus
    }

    /**
     * Parse 32-bit Universal MIDI Packets (UMP) from Android 13+ UMP endpoints,
     * extracting Message Type `0x2` (MIDI 1.0 Channel Voice messages).
     */
    fun parseUmpBytes(data: ByteArray, offset: Int, count: Int, timeMs: Long): List<MidiEvent> {
        val out = mutableListOf<MidiEvent>()
        var i = offset
        val end = (offset + count).coerceAtMost(data.size)
        while (i + 3 < end) {
            val b0 = data[i].toInt() and 0xFF
            val msgType = (b0 ushr 4) and 0x0F
            when (msgType) {
                0x2 -> { // 32-bit MIDI 1.0 Channel Voice message
                    val status = data[i + 1].toInt() and 0xFF
                    val d1 = data[i + 2].toInt() and 0x7F
                    val d2 = data[i + 3].toInt() and 0x7F
                    if (status in 0x80..0xEF) {
                        out.add(MidiEvent(timeMs, status, d1, d2))
                    }
                    i += 4
                }
                0x4, 0x5 -> i += 8 // 64-bit MIDI 2.0 / 64-bit Data
                0x3, 0xD, 0xF -> i += 16 // 128-bit Data / Flex / UMP Stream
                else -> i += 4 // 32-bit Utility / System
            }
        }
        return out
    }

    /**
     * Encode timestamped relative MIDI events (`timeMs >= 0`) into a canonical
     * Standard MIDI File Format 0 (`MThd` + `MTrk`, 480 PPQN @ 120 BPM = 0.96 ticks/ms).
     */
    fun encodeSmfFormat0(events: List<MidiEvent>): ByteArray {
        val ppqn = 480
        // 500,000 us/quarter note = 120 BPM -> 1 ms = 0.96 ticks.
        val track = ByteArrayOutputStream(256 + events.size * 5)

        // Meta event: Set Tempo = 500,000 us/qn (0x07A120) at tick 0.
        writeVlq(track, 0)
        track.write(0xFF)
        track.write(0x51)
        track.write(0x03)
        track.write(0x07)
        track.write(0xA1)
        track.write(0x20)

        var lastTick = 0L
        for (ev in events.sortedBy { it.timeMs }) {
            val tick = ((ev.timeMs.coerceAtLeast(0L) * ppqn * 2L) / 1000L).coerceAtLeast(lastTick)
            val delta = (tick - lastTick).toInt()
            lastTick = tick
            writeVlq(track, delta)
            track.write(ev.status and 0xFF)
            track.write(ev.data1 and 0x7F)
            val cmd = ev.status and 0xF0
            if (cmd != 0xC0 && cmd != 0xD0) {
                track.write(ev.data2 and 0x7F)
            }
        }

        // End of Track meta event.
        writeVlq(track, 0)
        track.write(0xFF)
        track.write(0x2F)
        track.write(0x00)

        val trackBytes = track.toByteArray()
        val smf = ByteArrayOutputStream(14 + 8 + trackBytes.size)
        // MThd header
        smf.write('M'.code); smf.write('T'.code); smf.write('h'.code); smf.write('d'.code)
        writeBe32(smf, 6) // header length
        writeBe16(smf, 0) // format 0
        writeBe16(smf, 1) // 1 track
        writeBe16(smf, ppqn)
        // MTrk header + payload
        smf.write('M'.code); smf.write('T'.code); smf.write('r'.code); smf.write('k'.code)
        writeBe32(smf, trackBytes.size)
        smf.write(trackBytes)
        return smf.toByteArray()
    }

    private fun writeVlq(out: ByteArrayOutputStream, value: Int) {
        var v = value.coerceAtLeast(0)
        val buf = IntArray(5)
        var len = 0
        buf[len++] = v and 0x7F
        v = v ushr 7
        while (v > 0) {
            buf[len++] = (v and 0x7F) or 0x80
            v = v ushr 7
        }
        for (k in len - 1 downTo 0) {
            out.write(buf[k])
        }
    }

    private fun writeBe16(out: ByteArrayOutputStream, v: Int) {
        out.write((v ushr 8) and 0xFF)
        out.write(v and 0xFF)
    }

    private fun writeBe32(out: ByteArrayOutputStream, v: Int) {
        out.write((v ushr 24) and 0xFF)
        out.write((v ushr 16) and 0xFF)
        out.write((v ushr 8) and 0xFF)
        out.write(v and 0xFF)
    }
}

/**
 * Strictly-local RAM rolling MIDI ring buffer (default 120 s) tracking Note
 * On/Off, velocity, CC 64 sustain pedal (including pedal state crossing the
 * start of a capture window), and pitch bend.
 *
 * Never writes to disk or network; explicit [captureWindow] slices a clean
 * [CapturedMidiClip] ready for piano-roll preview, Save, or Send.
 */
class MidiRollingHistory(
    private val maxWindowMs: Long = 120_000L,
) {
    private val events = ArrayDeque<MidiEvent>(2048)
    private val sustainBeforeBufferByChannel = HashMap<Int, Int>()
    private val liveSustainByChannel = HashMap<Int, Int>()
    private var lastNoteName: String? = null

    @Synchronized
    fun append(event: MidiEvent) {
        if (event.command !in setOf(0x80, 0x90, 0xB0, 0xE0)) return
        if (event.command == 0xB0 && event.data1 != 64) return // Keep CC 64 sustain (skip noisy CCs for now).

        events.addLast(event)
        if (event.isSustainCc) {
            liveSustainByChannel[event.channel] = event.data2
        } else if (event.isNoteOn) {
            lastNoteName = MidiCodec.pitchName(event.data1)
        }

        val cutoff = event.timeMs - maxWindowMs
        while (events.isNotEmpty() && events.first().timeMs < cutoff) {
            val evicted = events.removeFirst()
            if (evicted.isSustainCc) {
                sustainBeforeBufferByChannel[evicted.channel] = evicted.data2
            }
        }
    }

    @Synchronized
    fun clear() {
        events.clear()
        sustainBeforeBufferByChannel.clear()
        liveSustainByChannel.clear()
        lastNoteName = null
    }

    @Synchronized
    fun statusSnapshot(nowMs: Long): Triple<Int, Boolean, String?> {
        val cutoff = nowMs - maxWindowMs
        var noteCount = 0
        for (ev in events) {
            if (ev.timeMs >= cutoff && ev.isNoteOn) noteCount += 1
        }
        val sustainDown = liveSustainByChannel.values.any { it >= 64 }
        return Triple(noteCount, sustainDown, lastNoteName)
    }

    /**
     * Slice the last [windowSec] seconds of played MIDI into a self-contained
     * [CapturedMidiClip] with clean sustain entry/exit boundaries and a valid
     * Standard MIDI File (`.mid`). Returns `null` if no notes were played in
     * that window.
     */
    @Synchronized
    fun captureWindow(
        deviceName: String,
        windowSec: Int,
        nowMs: Long,
    ): CapturedMidiClip? {
        val windowMs = windowSec.coerceIn(5, 120) * 1000L
        val windowStart = nowMs - windowMs

        // Track sustain value entering `windowStart` across channels.
        val sustainAtStart = HashMap(sustainBeforeBufferByChannel)
        val sliced = mutableListOf<MidiEvent>()
        for (ev in events) {
            if (ev.timeMs < windowStart) {
                if (ev.isSustainCc) {
                    sustainAtStart[ev.channel] = ev.data2
                }
            } else if (ev.timeMs <= nowMs) {
                sliced.add(ev)
            }
        }

        val firstNoteIdx = sliced.indexOfFirst { it.isNoteOn }
        if (firstNoteIdx < 0) return null

        // Advance sustain state up to the first actual note so leading dead air is trimmed cleanly.
        val originMs = sliced[firstNoteIdx].timeMs
        for (i in 0 until firstNoteIdx) {
            val ev = sliced[i]
            if (ev.isSustainCc) {
                sustainAtStart[ev.channel] = ev.data2
            }
        }
        val trimmed = sliced.subList(firstNoteIdx, sliced.size)
        val rawDurationMs = (trimmed.last().timeMs - originMs).coerceAtLeast(250L)

        // Build normalized relative MIDI events, preserving initial sustain-down state
        // and closing any still-held notes + sustain pedal cleanly at the end.
        val relative = mutableListOf<MidiEvent>()
        val openNotes = HashMap<Pair<Int, Int>, Pair<Long, Int>>() // (ch, pitch) -> (startMs, vel)
        val notes = mutableListOf<MidiNoteSpan>()
        val sustainSpans = mutableListOf<MidiSustainSpan>()
        val activeSustainStart = HashMap<Int, Pair<Long, Int>>() // ch -> (startMs, maxVal)

        for ((ch, value) in sustainAtStart) {
            if (value >= 64) {
                relative.add(MidiEvent(0L, 0xB0 or (ch and 0x0F), 64, value))
                activeSustainStart[ch] = 0L to value
            }
        }

        for (ev in trimmed) {
            val relMs = (ev.timeMs - originMs).coerceAtLeast(0L)
            relative.add(ev.copy(timeMs = relMs))
            when {
                ev.isNoteOn -> {
                    val key = ev.channel to ev.data1
                    openNotes.remove(key)?.let { (st, vel) ->
                        notes.add(MidiNoteSpan(ev.data1, vel, st, relMs.coerceAtLeast(st + 20L), ev.channel))
                    }
                    openNotes[key] = relMs to ev.data2
                }
                ev.isNoteOff -> {
                    val key = ev.channel to ev.data1
                    openNotes.remove(key)?.let { (st, vel) ->
                        notes.add(MidiNoteSpan(ev.data1, vel, st, relMs.coerceAtLeast(st + 20L), ev.channel))
                    }
                }
                ev.isSustainCc -> {
                    val ch = ev.channel
                    if (ev.data2 >= 64) {
                        val cur = activeSustainStart[ch]
                        if (cur == null) {
                            activeSustainStart[ch] = relMs to ev.data2
                        } else if (ev.data2 > cur.second) {
                            activeSustainStart[ch] = cur.first to ev.data2
                        }
                    } else {
                        activeSustainStart.remove(ch)?.let { (st, maxV) ->
                            sustainSpans.add(MidiSustainSpan(st, relMs.coerceAtLeast(st + 10L), maxV))
                        }
                    }
                }
            }
        }

        val endMs = rawDurationMs + 120L
        for ((key, startAndVel) in openNotes) {
            val (ch, pitch) = key
            val (st, vel) = startAndVel
            relative.add(MidiEvent(endMs, 0x80 or (ch and 0x0F), pitch, 0))
            notes.add(MidiNoteSpan(pitch, vel, st, endMs, ch))
        }
        for ((ch, startAndMax) in activeSustainStart) {
            relative.add(MidiEvent(endMs, 0xB0 or (ch and 0x0F), 64, 0))
            sustainSpans.add(MidiSustainSpan(startAndMax.first, endMs, startAndMax.second))
        }

        notes.sortBy { it.startMs }
        val smfBytes = MidiCodec.encodeSmfFormat0(relative)
        val durSec = "%.1fs".format(endMs / 1000.0)
        val minP = notes.minOf { it.pitch }
        val maxP = notes.maxOf { it.pitch }
        val previewNotes = notes.take(24).joinToString(" ") { MidiCodec.pitchName(it.pitch) }
        val suffix = if (notes.size > 24) " …" else ""
        val susTag = if (sustainSpans.isNotEmpty()) " · sustain" else ""
        val summary = "[MIDI clip · $deviceName · $durSec · ${notes.size} notes$susTag · ${MidiCodec.pitchName(minP)}–${MidiCodec.pitchName(maxP)}] $previewNotes$suffix"

        return CapturedMidiClip(
            deviceName = deviceName,
            windowSec = windowSec,
            durationMs = endMs,
            notes = notes,
            sustainSpans = sustainSpans,
            smfBytes = smfBytes,
            summaryPrompt = summary,
        )
    }
}
