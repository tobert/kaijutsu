package dev.kaijutsu.android

import dev.kaijutsu.android.core.DeviceIdentity
import dev.kaijutsu.android.core.NotifyPayload
import dev.kaijutsu.android.core.PairUriParser
import dev.kaijutsu.android.core.TranscriptReply
import dev.kaijutsu.android.core.decodeTranscriptReply
import kotlinx.serialization.json.Json
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class ModelsTest {
    private val json = Json { ignoreUnknownKeys = true }

    @Test
    fun onlyExplicitSuccessfulNullIsUnchanged() {
        assertEquals(TranscriptReply.Unchanged, json.decodeTranscriptReply("""{"ok":"true","data":null}"""))
        assertNull(json.decodeTranscriptReply("""{"ok":"true"}"""))
        assertNull(json.decodeTranscriptReply("""{"ok":"false","data":null}"""))
        assertNull(json.decodeTranscriptReply("""{"ok":"true","data":{"context_id":"context-a"}}"""))
        assertNull(json.decodeTranscriptReply("not json"))
    }

    @Test
    fun decodesFullTranscriptWithOptionalRefreshToken() {
        val withToken = json.decodeTranscriptReply(
            """{"ok":"true","data":{"context_id":"context-a","blocks":[],"refresh_token":"stamp-a"}}""",
        ) as TranscriptReply.Snapshot
        assertEquals("context-a", withToken.value.contextId)
        assertEquals("stamp-a", withToken.value.refreshToken)
        assertEquals(0, withToken.value.blocks.size)

        val withoutToken = json.decodeTranscriptReply(
            """{"ok":"true","data":{"context_id":"context-a","blocks":[]}}""",
        ) as TranscriptReply.Snapshot
        assertNull(withoutToken.value.refreshToken)
    }

    @Test
    fun parsesContentFreeDriftNotifyPayload() {
        val raw = """
            {
              "v": 1,
              "kind": "drift_notify",
              "category": "attention",
              "context_id": "01a27f57-4d4e-71b0-8f16-b43e9373ec94",
              "context_label": "console",
              "sender": "senpai",
              "ref_id": "block-42",
              "title": "Senpai",
              "summary": null,
              "priority": "default"
            }
        """.trimIndent()
        val parsed = json.decodeFromString<NotifyPayload>(raw)
        assertEquals(1, parsed.v)
        assertEquals("senpai", parsed.sender)
        assertNull(parsed.summary)
        assertNull(parsed.askId)
    }

    @Test
    fun formatsDeviceSpecificKeyComment() {
        assertEquals(
            "pixel-11-pro-kaijutsu",
            DeviceIdentity.formatKeyComment("Pixel 11 Pro", "Pixel 11 Pro", "grizzly"),
        )
        assertEquals(
            "pixel-tablet-kaijutsu",
            DeviceIdentity.formatKeyComment(null, "Pixel Tablet", "tangorpro"),
        )
        assertEquals(
            "kitchens-tablet-kaijutsu",
            DeviceIdentity.formatKeyComment("Kitchen's Tablet!", "Pixel Tablet", "tangorpro"),
        )
        assertEquals(
            "android-device-kaijutsu",
            DeviceIdentity.formatKeyComment("", "unknown", null),
        )
    }

    @Test
    fun parsesKaijutsuPairQrUri() {
        val uri = "kaijutsu://pair?host=100.64.0.10&port=2222&user=console&fp=SHA256%3Aabc%2B%2F%3D123&name=Home%20Box"
        val parsed = PairUriParser.parse(uri)
        assertNotNull(parsed)
        assertEquals("Home Box", parsed!!.name)
        assertEquals("100.64.0.10", parsed.host)
        assertEquals(2222, parsed.port)
        assertEquals("console", parsed.username)
        assertEquals("SHA256:abc+/=123", parsed.pinnedFingerprint)

        assertNull(PairUriParser.parse("https://example.com/pair?host=100.64.0.10"))
        assertNull(PairUriParser.parse("kaijutsu://pair?port=2222"))
    }
}
