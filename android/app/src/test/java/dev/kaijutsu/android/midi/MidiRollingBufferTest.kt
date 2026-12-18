package dev.kaijutsu.android.midi

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class MidiRollingBufferTest {
    @Test
    fun parsesMidi1RunningStatusVelocityZeroAndUmpPackets() {
        // Note On C4 vel 96, running-status Note On E4 vel 88, CC 64 sustain 127, Note On C4 vel 0 (Note Off)
        val raw = byteArrayOf(
            0x90.toByte(), 60, 96,
            64, 88,
            0xFE.toByte(), // Active sensing (ignored, keeps running status)
            0xB0.toByte(), 64, 127,
            0x90.toByte(), 60, 0,
        )
        val (events, rs) = MidiCodec.parseMidi1Bytes(raw, 0, raw.size, timeMs = 1000L)
        assertEquals(0x90, rs)
        assertEquals(4, events.size)
        assertTrue(events[0].isNoteOn && events[0].data1 == 60)
        assertTrue(events[1].isNoteOn && events[1].data1 == 64)
        assertTrue(events[2].isSustainCc && events[2].data2 == 127)
        assertTrue(events[3].isNoteOff && events[3].data1 == 60)

        // Android 13+ UMP Type 2 MIDI 1.0 Channel Voice packet: Note On G4 vel 100
        val ump = byteArrayOf(0x20, 0x90.toByte(), 67, 100)
        val umpEvents = MidiCodec.parseUmpBytes(ump, 0, ump.size, timeMs = 2000L)
        assertEquals(1, umpEvents.size)
        assertTrue(umpEvents[0].isNoteOn && umpEvents[0].data1 == 67 && umpEvents[0].data2 == 100)
    }

    @Test
    fun rollingHistoryPreservesSustainAcrossBoundaryClosesHeldNotesAndEncodesSmf() {
        val history = MidiRollingHistory(maxWindowMs = 60_000L)

        // Pedal pressed BEFORE the 15s capture window starts.
        history.append(MidiEvent(timeMs = 10_000L, status = 0xB0, data1 = 64, data2 = 127))
        // C major arpeggio played inside the window (last note left held at capture time).
        history.append(MidiEvent(timeMs = 40_000L, status = 0x90, data1 = 60, data2 = 90))
        history.append(MidiEvent(timeMs = 40_500L, status = 0x80, data1 = 60, data2 = 0))
        history.append(MidiEvent(timeMs = 40_500L, status = 0x90, data1 = 64, data2 = 95))
        history.append(MidiEvent(timeMs = 41_000L, status = 0x90, data1 = 67, data2 = 100))

        // Empty window far in the future returns null.
        assertNull(history.captureWindow("RD-2000", windowSec = 15, nowMs = 99_000L))

        val clip = history.captureWindow("Roland RD-2000", windowSec = 15, nowMs = 42_000L)
        assertNotNull(clip)
        clip!!
        assertEquals(3, clip.noteCount)
        assertTrue("sustain from before window must carry into clip", clip.usedSustain)
        assertTrue("summary mentions pitches", clip.summaryPrompt.contains("C4 E4 G4"))
        assertTrue("summary mentions sustain", clip.summaryPrompt.contains("sustain"))

        // Verify valid Standard MIDI File header (`MThd` + `MTrk`).
        assertTrue(clip.smfBytes.size > 32)
        assertEquals("MThd", String(clip.smfBytes, 0, 4, Charsets.US_ASCII))
        assertEquals("MTrk", String(clip.smfBytes, 14, 4, Charsets.US_ASCII))
    }
}
