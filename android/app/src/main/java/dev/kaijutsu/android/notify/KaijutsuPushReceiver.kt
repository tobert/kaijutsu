package dev.kaijutsu.android.notify

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.core.app.NotificationCompat
import dev.kaijutsu.android.MainActivity
import dev.kaijutsu.android.core.NotifyPayload
import kotlinx.serialization.json.Json
import org.unifiedpush.android.connector.FailedReason
import org.unifiedpush.android.connector.MessagingReceiver
import org.unifiedpush.android.connector.data.PushEndpoint
import org.unifiedpush.android.connector.data.PushMessage

/**
 * UnifiedPush receiver backed by the `ntfy` Android app as distributor.
 *
 * Notifications are content-free by default (opaque reference + category) and
 * deep-link into the authenticated app (`kaijutsu://context/<id>` or
 * `kaijutsu://ask/<id>`). Ledger approvals are never executed blindly from the
 * notification shade.
 */
class KaijutsuPushReceiver : MessagingReceiver() {

    private val json = Json { ignoreUnknownKeys = true }

    override fun onMessage(context: Context, message: PushMessage, instance: String) {
        val raw = message.content.toString(Charsets.UTF_8)
        val payload = runCatching { json.decodeFromString<NotifyPayload>(raw) }.getOrNull() ?: return
        if (payload.v != 1) return

        showNotification(context, payload)
    }

    override fun onNewEndpoint(context: Context, endpoint: PushEndpoint, instance: String) {
        // Persist the UnifiedPush endpoint URL so the Pairing/Settings screen
        // can display it for `kaijutsu-notify` configuration.
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_ENDPOINT, endpoint.url)
            .apply()
    }

    override fun onRegistrationFailed(context: Context, reason: FailedReason, instance: String) {
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_LAST_ERROR, reason.name)
            .apply()
    }

    override fun onUnregistered(context: Context, instance: String) {
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .remove(KEY_ENDPOINT)
            .apply()
    }

    private fun showNotification(context: Context, payload: NotifyPayload) {
        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureChannel(nm)

        val deepLink = if (!payload.askId.isNullOrBlank()) {
            "kaijutsu://ask/${Uri.encode(payload.askId)}"
        } else {
            "kaijutsu://context/${Uri.encode(payload.contextId)}"
        }

        val intent = Intent(Intent.ACTION_VIEW, Uri.parse(deepLink), context, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pendingIntent = PendingIntent.getActivity(
            context,
            (payload.refId ?: payload.contextId).hashCode(),
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val target = payload.contextLabel?.takeIf { it.isNotBlank() } ?: payload.contextId
        val body = payload.summary?.takeIf { it.isNotBlank() }
            ?: if (!payload.askId.isNullOrBlank()) {
                "${payload.sender} requested review in $target"
            } else {
                "${payload.sender} pinged you in $target"
            }

        val notification = NotificationCompat.Builder(context, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(payload.title)
            .setContentText(body)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setAutoCancel(true)
            .setContentIntent(pendingIntent)
            .setPriority(
                when (payload.priority) {
                    "high", "urgent" -> NotificationCompat.PRIORITY_HIGH
                    "low" -> NotificationCompat.PRIORITY_LOW
                    else -> NotificationCompat.PRIORITY_DEFAULT
                }
            )
            .build()

        // Coalesce notifications per context (or per ask) so duplicates collapse cleanly.
        val notificationId = (payload.askId ?: payload.contextId).hashCode()
        nm.notify(notificationId, notification)
    }

    private fun ensureChannel(nm: NotificationManager) {
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Kaijutsu Attention",
            NotificationManager.IMPORTANCE_DEFAULT,
        ).apply {
            description = "Intentional notifications from Astra and Kaijutsu characters"
        }
        nm.createNotificationChannel(channel)
    }

    companion object {
        const val CHANNEL_ID = "kaijutsu_attention_v1"
        const val PREFS_NAME = "kaijutsu_push_prefs"
        const val KEY_ENDPOINT = "unifiedpush_endpoint"
        const val KEY_LAST_ERROR = "unifiedpush_error"
    }
}
