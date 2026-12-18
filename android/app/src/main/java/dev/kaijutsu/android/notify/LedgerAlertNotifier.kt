package dev.kaijutsu.android.notify

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import dev.kaijutsu.android.MainActivity
import dev.kaijutsu.android.core.MobileAskRow

enum class LedgerAlertKind { ForMe, Stale }

data class LedgerAlert(
    val requestId: String,
    val kind: LedgerAlertKind,
    val title: String,
    val body: String,
)

data class LedgerAlertDiff(
    val toNotify: List<LedgerAlert>,
    val toCancelRequestIds: Set<String>,
)

/**
 * Pure, JVM-testable ledger notification state machine enforcing:
 * - Immediate alert when an open ask arrives answerable by you (`offer.review`).
 * - Escalation alert when ANY open ask sits unanswered for >= [staleAfterMs] (default 2 min).
 * - Exact `(requestId, kind)` deduplication (at most once per stage; stale supersedes initial).
 * - Automatic cancellation when a previously alerted ask closes.
 */
class LedgerAlertTracker(
    private val staleAfterMs: Long = DEFAULT_STALE_AFTER_MS,
) {
    private val notified = mutableSetOf<Pair<String, LedgerAlertKind>>()
    private val activeNotifiedIds = mutableSetOf<String>()

    fun evaluate(asks: List<MobileAskRow>, nowMs: Long): LedgerAlertDiff {
        val openAsks = asks.filter { it.isOpen }
        val openIds = openAsks.map { it.requestId }.toSet()

        val closed = activeNotifiedIds.filter { it !in openIds }.toSet()
        activeNotifiedIds.removeAll(closed)
        notified.removeAll { (reqId, _) -> reqId !in openIds }

        val toNotify = mutableListOf<LedgerAlert>()
        for (ask in openAsks) {
            val ageMs = if (ask.createdAtMs > 0L) (nowMs - ask.createdAtMs).coerceAtLeast(0L) else 0L
            val isStale = staleAfterMs > 0L && ageMs >= staleAfterMs
            val isForMe = ask.offer.review

            val stage = when {
                isStale && (ask.requestId to LedgerAlertKind.Stale) !in notified -> LedgerAlertKind.Stale
                isForMe && (ask.requestId to LedgerAlertKind.ForMe) !in notified -> LedgerAlertKind.ForMe
                else -> null
            } ?: continue

            if (stage == LedgerAlertKind.Stale) {
                notified.add(ask.requestId to LedgerAlertKind.ForMe)
            }
            notified.add(ask.requestId to stage)
            activeNotifiedIds.add(ask.requestId)

            val who = ask.performer?.takeIf { it.isNotBlank() } ?: "Kaijutsu"
            val where = ask.contextLabel?.takeIf { it.isNotBlank() } ?: "ledger"
            val (title, body) = when (stage) {
                LedgerAlertKind.ForMe -> "Approval needed" to "$who requested review in $where"
                LedgerAlertKind.Stale -> {
                    val mins = (ageMs / 60_000L).coerceAtLeast(1L)
                    "Ledger item waiting ${mins}m+" to "$who still waiting in $where"
                }
            }
            toNotify.add(
                LedgerAlert(
                    requestId = ask.requestId,
                    kind = stage,
                    title = title,
                    body = body,
                ),
            )
        }

        return LedgerAlertDiff(
            toNotify = toNotify,
            toCancelRequestIds = closed,
        )
    }

    companion object {
        const val DEFAULT_STALE_AFTER_MS: Long = 120_000L
    }
}

/**
 * Local Android notifier for live ledger asks while the app is connected
 * (complements `kaijutsu-notify` + UnifiedPush for when the device is asleep).
 *
 * Notifications stay content-free (performer + context label only, no command
 * text) and deep-link to `kaijutsu://ask/<id>` so approvals happen strictly
 * authenticated in-app.
 */
class LedgerAlertNotifier(private val context: Context) {
    private val tracker = LedgerAlertTracker()

    fun onAsksUpdated(
        asks: List<MobileAskRow>,
        suppressVisualPost: Boolean,
        nowMs: Long = System.currentTimeMillis(),
    ) {
        val diff = tracker.evaluate(asks, nowMs)
        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager

        for (closedId in diff.toCancelRequestIds) {
            nm.cancel(notificationIdFor(closedId))
        }

        if (suppressVisualPost || diff.toNotify.isEmpty()) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            return
        }

        ensureChannel(nm)
        for (alert in diff.toNotify) {
            val deepLink = "kaijutsu://ask/${Uri.encode(alert.requestId)}"
            val intent = Intent(Intent.ACTION_VIEW, Uri.parse(deepLink), context, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            }
            val pendingIntent = PendingIntent.getActivity(
                context,
                alert.requestId.hashCode(),
                intent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )

            val notification = NotificationCompat.Builder(context, CHANNEL_ID)
                .setSmallIcon(android.R.drawable.ic_dialog_alert)
                .setContentTitle(alert.title)
                .setContentText(alert.body)
                .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
                .setCategory(NotificationCompat.CATEGORY_REMINDER)
                .setPriority(NotificationCompat.PRIORITY_HIGH)
                .setAutoCancel(true)
                .setContentIntent(pendingIntent)
                .build()

            nm.notify(notificationIdFor(alert.requestId), notification)
        }
    }

    private fun ensureChannel(nm: NotificationManager) {
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Kaijutsu Ledger Approvals",
            NotificationManager.IMPORTANCE_HIGH,
        ).apply {
            description = "Alerts when a ledger item needs your review or sits unanswered for 2+ minutes"
        }
        nm.createNotificationChannel(channel)
    }

    private fun notificationIdFor(requestId: String): Int = requestId.hashCode()

    companion object {
        const val CHANNEL_ID = "kaijutsu_ledger_v1"
    }
}
