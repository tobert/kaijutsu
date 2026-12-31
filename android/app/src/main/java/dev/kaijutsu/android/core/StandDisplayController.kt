package dev.kaijutsu.android.core

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.provider.Settings
import android.view.WindowManager
import androidx.core.content.ContextCompat

/**
 * Lenovo ZUI Reading Mode preference while Music Stand Mode is active.
 *
 * Verified against `ZuiReadingModeService` on Lenovo Idea Tab Pro Gen 2 (TB390FU):
 * - `Settings.Secure["readingmode_switch"]`: `1` = on (also drops refresh to 30 Hz
 *   when `readingmode_lowrefresh=1`), `0` = off.
 * - `Settings.Secure["readingmode_type"]`: `1` = `COLOR` (chromatic paper),
 *   `2` = `BLACK_WHITE` (monochrome e-ink).
 */
enum class StandReadingMode(
    val prefValue: String,
    val label: String,
    val zuiType: Int?,
) {
    Off("off", "Off", null),
    Color("color", "Color", 1),
    BlackWhite("bw", "B&W", 2),
    ;

    fun next(): StandReadingMode = when (this) {
        Off -> Color
        Color -> BlackWhite
        BlackWhite -> Off
    }

    companion object {
        fun fromPref(raw: String?): StandReadingMode =
            entries.firstOrNull { it.prefValue == raw } ?: Color
    }
}

/**
 * Per-Activity window brightness override while Music Stand Mode is active.
 * Uses `WindowManager.LayoutParams.screenBrightness` (no system permissions needed)
 * and restores `BRIGHTNESS_OVERRIDE_NONE` (`-1f`) when leaving Stand Mode.
 */
enum class StandBrightnessMode(
    val prefValue: String,
    val label: String,
    val windowValue: Float,
) {
    Auto("auto", "Auto", WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE),
    Dim("dim", "50%", 0.50f),
    Medium("medium", "75%", 0.75f),
    Bright("bright", "90%", 0.90f),
    Max("max", "100%", 1.00f),
    ;

    companion object {
        fun fromPref(raw: String?): StandBrightnessMode =
            entries.firstOrNull { it.prefValue == raw } ?: Auto
    }
}

data class StandDisplayCapabilities(
    val supportsLenovoReadingMode: Boolean = false,
    val hasWriteSecureSettings: Boolean = false,
)

data class ReadingModeSnapshot(
    val switchOn: Int,
    val type: Int?,
)

/**
 * Pure layout & display policy helpers for Music Stand Mode (JVM-testable).
 */
object StandDisplayPolicy {
    /**
     * Wide tablets default the right-hand Live Feed drawer open ONLY in landscape.
     * Large portrait tablets (e.g. Lenovo TB390FU at 973×1557 dp) exceed 840 dp width
     * in portrait too, so keeping the feed collapsed by default gives sheet music the
     * full horizontal staff width while leaving the 1-tap toggle available.
     */
    fun defaultFeedOpen(widthDp: Int, heightDp: Int): Boolean =
        widthDp >= 840 && widthDp > heightDp
}

/**
 * Manages Stand Mode window brightness and optional Lenovo ZUI Reading Mode.
 */
object StandDisplayController {
    private const val KEY_READING_MODE_SWITCH = "readingmode_switch"
    private const val KEY_READING_MODE_TYPE = "readingmode_type"

    fun detectCapabilities(context: Context): StandDisplayCapabilities {
        val resolver = context.contentResolver
        val supported = runCatching {
            Settings.Secure.getString(resolver, KEY_READING_MODE_SWITCH) != null
        }.getOrDefault(false)
        val granted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.WRITE_SECURE_SETTINGS,
        ) == PackageManager.PERMISSION_GRANTED
        return StandDisplayCapabilities(
            supportsLenovoReadingMode = supported,
            hasWriteSecureSettings = granted,
        )
    }

    fun applyWindowBrightness(activity: Activity?, mode: StandBrightnessMode) {
        val window = activity?.window ?: return
        val attrs = window.attributes
        if (attrs.screenBrightness != mode.windowValue) {
            attrs.screenBrightness = mode.windowValue
            window.attributes = attrs
        }
    }

    fun clearWindowBrightness(activity: Activity?) {
        applyWindowBrightness(activity, StandBrightnessMode.Auto)
    }

    fun captureReadingMode(context: Context): ReadingModeSnapshot? {
        val resolver = context.contentResolver
        val rawSwitch = runCatching {
            Settings.Secure.getString(resolver, KEY_READING_MODE_SWITCH)
        }.getOrNull() ?: return null
        val switchInt = rawSwitch.toIntOrNull() ?: 0
        val typeInt = runCatching {
            Settings.Secure.getString(resolver, KEY_READING_MODE_TYPE)?.toIntOrNull()
        }.getOrNull()
        return ReadingModeSnapshot(switchOn = switchInt, type = typeInt)
    }

    fun applyReadingMode(
        context: Context,
        mode: StandReadingMode,
        baseline: ReadingModeSnapshot?,
    ): Boolean {
        if (!detectCapabilities(context).let { it.supportsLenovoReadingMode && it.hasWriteSecureSettings }) {
            return false
        }
        val resolver = context.contentResolver
        return runCatching {
            val targetType = mode.zuiType
            if (targetType == null) {
                restoreReadingMode(context, baseline)
            } else {
                Settings.Secure.putInt(resolver, KEY_READING_MODE_TYPE, targetType)
                Settings.Secure.putInt(resolver, KEY_READING_MODE_SWITCH, 1)
            }
            true
        }.getOrDefault(false)
    }

    fun restoreReadingMode(context: Context, baseline: ReadingModeSnapshot?) {
        if (baseline == null) return
        if (!detectCapabilities(context).let { it.supportsLenovoReadingMode && it.hasWriteSecureSettings }) {
            return
        }
        val resolver = context.contentResolver
        runCatching {
            Settings.Secure.putInt(resolver, KEY_READING_MODE_SWITCH, baseline.switchOn)
            if (baseline.type != null) {
                Settings.Secure.putInt(resolver, KEY_READING_MODE_TYPE, baseline.type)
            }
        }
    }
}
