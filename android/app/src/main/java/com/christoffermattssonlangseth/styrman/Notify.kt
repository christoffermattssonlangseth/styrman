// Notifications. The Mac pushes through Firebase (Push.kt) when this build has a Firebase
// config; without one, while "Notify me in the background" is on, WatchService keeps the
// connection open and the phone notices status changes itself.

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
data class Alert(val session: String, val title: String, val body: String?, val approval: Boolean = false)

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
                s.status == SessionStatus.NeedsApproval -> Alert(s.id, "$who needs your approval", s.activity, approval = true)
                // A helper (`styr ask`) waiting is resting, not waiting for the user.
                before == SessionStatus.Working && s.status == SessionStatus.Waiting && s.helperOf == null ->
                    Alert(s.id, "$who is done", s.activity)
                else -> null
            }
        }
    }
}

object Notifier {
    const val CHANNEL_APPROVALS = "approvals"
    const val CHANNEL_QUESTIONS = "questions"
    const val CHANNEL_FINISHED = "finished"
    const val CHANNEL_OTHER = "other"
    const val WATCHING = "watching"
    const val EXTRA_SESSION = "session"
    const val EXTRA_MACHINE = "machine"
    const val EXTRA_REQUEST = "request"
    const val EXTRA_OPTION = "option"
    const val EXTRA_TITLE = "title"
    const val EXTRA_TAG = "tag"
    const val WATCHING_ID = 1

    private fun prefs(context: Context) = context.getSharedPreferences("settings", Context.MODE_PRIVATE)

    fun enabled(context: Context) = prefs(context).getBoolean("notify_background", false)

    fun setEnabled(context: Context, on: Boolean) = prefs(context).edit().putBoolean("notify_background", on).apply()

    fun hasAskedPermission(context: Context) = prefs(context).getBoolean("asked_notifications", false)

    fun markAskedPermission(context: Context) = prefs(context).edit().putBoolean("asked_notifications", true).apply()

    fun allowed(context: Context) = Build.VERSION.SDK_INT < 33 ||
        context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED

    fun channels(context: Context) {
        val nm = context.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(CHANNEL_APPROVALS, "Approvals", NotificationManager.IMPORTANCE_HIGH))
        nm.createNotificationChannel(NotificationChannel(CHANNEL_QUESTIONS, "Questions", NotificationManager.IMPORTANCE_HIGH))
        nm.createNotificationChannel(NotificationChannel(CHANNEL_FINISHED, "Finished", NotificationManager.IMPORTANCE_DEFAULT))
        nm.createNotificationChannel(NotificationChannel(CHANNEL_OTHER, "Other", NotificationManager.IMPORTANCE_DEFAULT))
        nm.createNotificationChannel(
            NotificationChannel(WATCHING, "Watching in the background", NotificationManager.IMPORTANCE_LOW).apply {
                setShowBadge(false)
            },
        )
    }

    /** Opens the app, on [session] (and [machine]) if given. */
    private fun open(context: Context, session: String?, machine: String? = null): PendingIntent {
        val intent = Intent(context, MainActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        if (session != null) intent.putExtra(EXTRA_SESSION, session)
        if (!machine.isNullOrBlank()) intent.putExtra(EXTRA_MACHINE, machine)
        val reqCode = ((session ?: "") + "|" + (machine ?: "")).hashCode()
        return PendingIntent.getActivity(
            context, reqCode, intent,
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
    fun post(context: Context, alert: Alert, machine: String? = null) {
        if (!allowed(context)) return
        channels(context)
        val channel = if (alert.approval) CHANNEL_APPROVALS else CHANNEL_FINISHED
        val n = Notification.Builder(context, channel)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(alert.title)
            .apply { alert.body?.let { setContentText(it).setStyle(Notification.BigTextStyle().bigText(it)) } }
            .setContentIntent(open(context, alert.session, machine))
            .setAutoCancel(true)
            .setCategory(Notification.CATEGORY_MESSAGE)
            .build()
        context.getSystemService(NotificationManager::class.java).notify(alert.session, 0, n)
    }

    /** Post a notification built from an FCM push message, with optional Allow/Deny actions. */
    fun postPush(context: Context, spec: PushNotificationSpec) {
        if (!allowed(context)) return
        channels(context)
        val builder = Notification.Builder(context, spec.channelId)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(spec.title)
            .apply {
                if (spec.body.isNotBlank()) {
                    setContentText(spec.body)
                    setStyle(Notification.BigTextStyle().bigText(spec.body))
                }
            }
            .setContentIntent(open(context, spec.session, spec.machine))
            .setAutoCancel(true)
            .setCategory(Notification.CATEGORY_MESSAGE)

        if (spec.session != null && spec.request != null) {
            spec.actions.forEachIndexed { index, action ->
                val intent = Intent(context, PermissionActionReceiver::class.java)
                    .putExtra(EXTRA_SESSION, spec.session)
                    .putExtra(EXTRA_MACHINE, spec.machine)
                    .putExtra(EXTRA_REQUEST, spec.request)
                    .putExtra(EXTRA_OPTION, action.optionId)
                    .putExtra(EXTRA_TITLE, spec.title)
                    .putExtra(EXTRA_TAG, spec.tag)
                val code = "${spec.tag}:${spec.request}:${action.optionId}:$index".hashCode()
                val pi = PendingIntent.getBroadcast(
                    context, code, intent,
                    PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                )
                builder.addAction(Notification.Action.Builder(null, action.label, pi).build())
            }
        }
        context.getSystemService(NotificationManager::class.java).notify(spec.tag, 0, builder.build())
    }

    /** Follow-up notification when answering an approval from the shade failed. */
    fun postAnswerFailed(
        context: Context,
        title: String,
        body: String,
        session: String,
        machine: String?,
        request: String,
    ) {
        if (!allowed(context)) return
        channels(context)
        val n = Notification.Builder(context, CHANNEL_APPROVALS)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(title)
            .setContentText(body)
            .setStyle(Notification.BigTextStyle().bigText(body))
            .setContentIntent(open(context, session, machine))
            .setAutoCancel(true)
            .setCategory(Notification.CATEGORY_ERROR)
            .build()
        context.getSystemService(NotificationManager::class.java).notify("answer-failed-$request", 0, n)
    }

    fun cancel(context: Context, session: String) =
        context.getSystemService(NotificationManager::class.java).cancel(session, 0)
}
