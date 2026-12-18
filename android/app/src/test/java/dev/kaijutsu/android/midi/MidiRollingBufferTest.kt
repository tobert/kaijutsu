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
        // Empty window with only sustain pedal (no notes) returns null.
        assertNull(history.captureWindow("RD-2000", windowSec = 15, nowMs = 30_000L))

        // C major arpeggio played inside the window (last note left held at capture time).
        history.append(MidiEvent(timeMs = 40_000L, status = 0x90, data1 = 60, data2 = 90))
        history.append(MidiEvent(timeMs = 40_500L, status = 0x80, data1 = 60, data2 = 0))
        history.append(MidiEvent(timeMs = 40_500L, status = 0x90, data1 = 64, data2 = 95))
        history.append(MidiEvent(timeMs = 41_000L, status = 0x90, data1 = 67, data2 = 100))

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

    @Test
    fun rollingHistoryPreservesNotesHeldAtStartAndMarksDiscontinuityGaps() {
        val history = MidiRollingHistory(maxWindowMs = 60_000L)

        // Note C3 + sustain held BEFORE the 15s capture window begins (t=20s vs windowStart=25s).
        history.append(MidiEvent(timeMs = 20_000L, status = 0xB0, data1 = 64, data2 = 127))
        history.append(MidiEvent(timeMs = 20_100L, status = 0x90, data1 = 48, data2 = 84))
        // Released inside window at t=27s.
        history.append(MidiEvent(timeMs = 27_000L, status = 0x80, data1 = 48, data2 = 0))
        // New chord note G4 starts at t=30s, then USB unplugs at t=32s before Note Off!
        history.append(MidiEvent(timeMs = 30_000L, status = 0x90, data1 = 67, data2 = 96))
        history.recordGap(timeMs = 32_000L, reason = "usb disconnected")
        // Reconnected and plays Bb4 at t=35s–36s.
        history.append(MidiEvent(timeMs = 35_000L, status = 0x90, data1 = 70, data2 = 92))
        history.append(MidiEvent(timeMs = 36_000L, status = 0x80, data1 = 70, data2 = 0))

        val clip = history.captureWindow("Roland RD-2000", windowSec = 15, nowMs = 40_000L)
        assertNotNull(clip)
        clip!!

        // Held note C3 from before windowStart must be preserved at t=0 and flagged heldFromStart.
        val heldC3 = clip.notes.firstOrNull { it.pitch == 48 }
        assertNotNull("held note entering windowStart must be preserved", heldC3)
        assertTrue(heldC3!!.heldFromStart)
        assertEquals(0L, heldC3.startMs)
        assertEquals(2_000L, heldC3.endMs)

        // G4 must be closed synthetically at the gap boundary (t=32s - 25s = 7_000ms), NOT stretched to clip end.
        val g4 = clip.notes.firstOrNull { it.pitch == 67 }
        assertNotNull(g4)
        assertTrue(g4!!.clippedAtEnd)
        assertEquals(7_000L, g4.endMs)

        // Gap marker must appear in clip metadata, summary, AND SMF track text meta event.
        assertEquals(1, clip.gaps.size)
        assertEquals("usb disconnected", clip.gaps[0].reason)
        assertTrue(clip.summaryPrompt.contains("held-in"))
        assertTrue(clip.summaryPrompt.contains("1 gap (usb disconnected)"))
        val smfAscii = String(clip.smfBytes, Charsets.ISO_8859_1)
        assertTrue("SMF track should carry FF 01 gap meta text", smfAscii.contains("gap: usb disconnected"))
    }
}
