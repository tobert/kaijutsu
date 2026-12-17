package dev.kaijutsu.android.core

import android.content.Context
import android.os.Build
import android.provider.Settings
import java.util.Locale

/**
 * Derives a human-readable device name and a clean OpenSSH key comment from
 * Android's device settings / hardware model rather than hardcoding a single
 * device name.
 */
object DeviceIdentity {
    fun displayName(context: Context): String {
        val raw = runCatching {
            Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
        }.getOrNull()
        return pickDisplayName(raw, Build.MODEL, Build.DEVICE)
    }

    fun sshKeyComment(context: Context): String {
        val raw = runCatching {
            Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
        }.getOrNull()
        return formatKeyComment(raw, Build.MODEL, Build.DEVICE)
    }

    internal fun pickDisplayName(deviceName: String?, model: String?, device: String?): String {
        return listOf(deviceName, model, device)
            .mapNotNull { it?.trim()?.takeIf(String::isNotEmpty) }
            .firstOrNull { !it.equals("unknown", ignoreCase = true) }
            ?: "Android device"
    }

    internal fun formatKeyComment(deviceName: String?, model: String?, device: String?): String {
        val base = pickDisplayName(deviceName, model, device)
            .lowercase(Locale.US)
            .replace(Regex("['’]"), "")
            .replace(Regex("[^a-z0-9]+"), "-")
            .trim('-')
            .ifEmpty { "android" }
        val suffix = "-kaijutsu"
        return if (base.endsWith(suffix)) {
            base.take(48)
        } else {
            val maxBase = (48 - suffix.length).coerceAtLeast(1)
            base.take(maxBase).trimEnd('-') + suffix
        }
    }
}
