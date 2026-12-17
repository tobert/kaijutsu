package dev.kaijutsu.android

import dev.kaijutsu.android.core.DeviceIdentity
import dev.kaijutsu.android.core.NotifyPayload
import kotlinx.serialization.json.Json
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ModelsTest {
    private val json = Json { ignoreUnknownKeys = true }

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
}
