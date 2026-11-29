// Background notifications without Google: the Mac only pushes through Apple, so while
// "Notify me in the background" is on, WatchService keeps the connection open and the
// phone notices status changes itself.

package com.christoffermattssonlangseth.styrman

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build

/** Something a session needs the user for. */
data class Alert(val session: String, val title: String, val body: String?)

/** Decides when a session's status change needs the user: once per transition. */
class Alerts {
    private val last = HashMap<String, SessionStatus>()

    /** Note [s]'s status; an alert if it just changed into needing the user. */
    fun check(s: SessionSummary): Alert? = alertFor(last.put(s.id, s.status), s)

    fun forget(id: String) { last.remove(id) }
    fun clear() = last.clear()

    companion object {
        /** [before]: the status last seen; null for a session not seen before (on first
         *  load everything would look new, so nothing is). */
        fun alertFor(before: SessionStatus?, s: SessionSummary): Alert? {
            if (before == null || before == s.status || !s.shared) return null
            val who = "${s.agent.displayName} · ${s.name ?: s.repoName}"
            return when {
                s.status == SessionStatus.NeedsApproval -> Alert(s.id, "$who needs your approval", s.activity)
                // A helper (`styr ask`) waiting is resting, not waiting for the user.
                before == SessionStatus.Working && s.status == SessionStatus.Waiting && s.helperOf == null ->
                    Alert(s.id, "$who is done", s.activity)
                else -> null
            }
        }
    }
}

object Notifier {
    const val ALERTS = "alerts"
    const val WATCHING = "watching"
    const val EXTRA_SESSION = "session"
    const val WATCHING_ID = 1

    private fun prefs(context: Context) = context.getSharedPreferences("settings", Context.MODE_PRIVATE)

    fun enabled(context: Context) = prefs(context).getBoolean("notify_background", false)

    fun setEnabled(context: Context, on: Boolean) = prefs(context).edit().putBoolean("notify_background", on).apply()

    fun allowed(context: Context) = Build.VERSION.SDK_INT < 33 ||
        context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED

    fun channels(context: Context) {
        val nm = context.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(ALERTS, "Sessions that need you", NotificationManager.IMPORTANCE_HIGH))
        nm.createNotificationChannel(
            NotificationChannel(WATCHING, "Watching in the background", NotificationManager.IMPORTANCE_LOW).apply {
                setShowBadge(false)
            },
        )
    }

    /** Opens the app, on [session] if given. */
    private fun open(context: Context, session: String?): PendingIntent {
        val intent = Intent(context, MainActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        if (session != null) intent.putExtra(EXTRA_SESSION, session)
        // Request code per session, so each notification keeps its own extra.
        return PendingIntent.getActivity(
            context, session?.hashCode() ?: 0, intent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
    }

    fun watching(context: Context): Notification {
        channels(context)
        return Notification.Builder(context, WATCHING)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle("Styrman is watching your agents")
            .setContentIntent(open(context, null))
            .setOngoing(true)
            .build()
    }

    /** One notification per session: a newer one replaces it. */
    fun post(context: Context, alert: Alert) {
        if (!allowed(context)) return
        channels(context)
        val n = Notification.Builder(context, ALERTS)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(alert.title)
            .apply { alert.body?.let { setContentText(it).setStyle(Notification.BigTextStyle().bigText(it)) } }
            .setContentIntent(open(context, alert.session))
            .setAutoCancel(true)
            .setCategory(Notification.CATEGORY_MESSAGE)
            .build()
        context.getSystemService(NotificationManager::class.java).notify(alert.session, 0, n)
    }

    fun cancel(context: Context, session: String) =
        context.getSystemService(NotificationManager::class.java).cancel(session, 0)
}
