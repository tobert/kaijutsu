package dev.kaijutsu.android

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
              "context_label": "astra",
              "sender": "astra",
              "ref_id": "block-42",
              "title": "Astra",
              "summary": null,
              "priority": "default"
            }
        """.trimIndent()
        val parsed = json.decodeFromString<NotifyPayload>(raw)
        assertEquals(1, parsed.v)
        assertEquals("astra", parsed.sender)
        assertNull(parsed.summary)
        assertNull(parsed.askId)
    }
}
