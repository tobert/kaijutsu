package dev.kaijutsu.android.core

import android.content.Context
import android.content.SharedPreferences
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import java.net.URI
import java.net.URLDecoder
import java.nio.charset.StandardCharsets

/**
 * Saved Kaijutsu server endpoint for quick switching in the pairing sheet.
 */
@Serializable
data class SavedServer(
    val name: String,
    val host: String,
    val port: Int = 2222,
    val username: String = "console",
    @SerialName("pinned_fingerprint") val pinnedFingerprint: String? = null,
) {
    val displayTitle: String
        get() = if (name.isNotBlank() && name != host) "$name ($host:$port)" else "$host:$port"
}

/**
 * Live Tailscale VPN / MagicDNS detection via Android's `ConnectivityManager`
 * (uses existing `ACCESS_NETWORK_STATE`, requires no API keys or Tailscale SDK).
 */
data class TailscaleStatus(
    val vpnActive: Boolean,
    val tailnetDomain: String?,
)

object TailscaleDetector {
    fun detect(context: Context): TailscaleStatus {
        val cm = context.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
            ?: return TailscaleStatus(false, null)
        return runCatching {
            val active = cm.activeNetwork
            val caps = active?.let { cm.getNetworkCapabilities(it) }
            val lp = active?.let { cm.getLinkProperties(it) }
            val isVpn = caps?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true
            val domains = lp?.domains.orEmpty()
                .split(' ', ',', ';')
                .map { it.trim() }
                .filter { it.isNotEmpty() }
            val tsDomain = domains.firstOrNull { it.endsWith(".ts.net", ignoreCase = true) }
            val hasQuad100 = lp?.dnsServers?.any { it.hostAddress == "100.100.100.100" } == true
            TailscaleStatus(
                vpnActive = isVpn && (tsDomain != null || hasQuad100),
                tailnetDomain = tsDomain,
            )
        }.getOrDefault(TailscaleStatus(false, null))
    }
}

/**
 * Parses `kaijutsu://pair?host=...&port=...&user=...&fp=...&name=...` URIs
 * emitted by `kaijutsu-server pair-qr`. Pure JVM implementation so unit tests
 * run without Android framework stubs.
 */
object PairUriParser {
    fun parse(raw: String): SavedServer? {
        val trimmed = raw.trim()
        val uri = runCatching { URI(trimmed) }.getOrNull() ?: return null
        if (!uri.scheme.equals("kaijutsu", ignoreCase = true)) return null
        if (!uri.host.equals("pair", ignoreCase = true)) return null

        val query = uri.rawQuery ?: return null
        val params = mutableMapOf<String, String>()
        query.split('&').forEach { part ->
            if (part.isEmpty()) return@forEach
            val idx = part.indexOf('=')
            if (idx <= 0) return@forEach
            val k = decode(part.substring(0, idx))
            val v = decode(part.substring(idx + 1))
            params[k] = v
        }

        val host = params["host"]?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        val port = params["port"]?.trim()?.toIntOrNull()?.takeIf { it in 1..65535 } ?: 2222
        val user = params["user"]?.trim()?.takeIf { it.isNotEmpty() } ?: "console"
        val fp = params["fp"]?.trim()?.takeIf { it.startsWith("SHA256:") }
        val name = params["name"]?.trim()?.takeIf { it.isNotEmpty() } ?: host
        return SavedServer(
            name = name,
            host = host,
            port = port,
            username = user,
            pinnedFingerprint = fp,
        )
    }

    private fun decode(s: String): String =
        URLDecoder.decode(s, StandardCharsets.UTF_8.name())
}

/**
 * Persists saved Kaijutsu server profiles in `SharedPreferences`, migrating any
 * legacy single-host entry automatically.
 */
class ServerProfileStore(private val prefs: SharedPreferences) {
    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
    }

    fun loadAll(): List<SavedServer> {
        val raw = prefs.getString(KEY_SERVERS, null)
        if (!raw.isNullOrBlank()) {
            val decoded = runCatching { json.decodeFromString<List<SavedServer>>(raw) }.getOrNull()
            if (decoded != null) return decoded
        }
        // Migrate existing single-host prefs if present.
        val legacyHost = prefs.getString("host", "")?.trim().orEmpty()
        if (legacyHost.isNotEmpty()) {
            val migrated = listOf(
                SavedServer(
                    name = legacyHost,
                    host = legacyHost,
                    port = prefs.getInt("port", 2222),
                    username = prefs.getString("username", "console") ?: "console",
                    pinnedFingerprint = prefs.getString("pinned_fingerprint", null),
                )
            )
            saveAll(migrated)
            return migrated
        }
        return emptyList()
    }

    fun upsert(server: SavedServer): List<SavedServer> {
        val clean = server.copy(
            name = server.name.trim().ifEmpty { server.host.trim() },
            host = server.host.trim(),
            username = server.username.trim().ifEmpty { "console" },
            pinnedFingerprint = server.pinnedFingerprint?.trim()?.takeIf { it.isNotEmpty() },
        )
        val remaining = loadAll().filterNot {
            it.host.equals(clean.host, ignoreCase = true) && it.port == clean.port
        }
        val updated = listOf(clean) + remaining
        saveAll(updated)
        return updated
    }

    fun remove(server: SavedServer): List<SavedServer> {
        val updated = loadAll().filterNot {
            it.host.equals(server.host, ignoreCase = true) && it.port == server.port
        }
        saveAll(updated)
        return updated
    }

    private fun saveAll(list: List<SavedServer>) {
        prefs.edit().putString(KEY_SERVERS, json.encodeToString(list)).apply()
    }

    companion object {
        private const val KEY_SERVERS = "saved_servers_v1"
    }
}
