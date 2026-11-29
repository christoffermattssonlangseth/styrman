package com.christoffermattssonlangseth.styrman

import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder

/**
 * Keeps the app's one connection to the Mac open while the app is in the background, so
 * sessions that need the user can be notified (see [Alerts]). Runs only while "Notify me
 * in the background" is on, with its own quiet notification.
 *
 * Type `specialUse`: a long-lived socket waiting for status changes fits none of the
 * other types. `dataSync` is for finite transfers and, from Android 15 (targetSdk 35+),
 * is cut off after 6 hours a day; `remoteMessaging` is for relaying text messages.
 */
class WatchService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (!Notifier.enabled(this)) {
            stopSelf()
            return START_NOT_STICKY
        }
        val started = runCatching {
            // Before Android 14 there's no such type; the manifest's is used.
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(Notifier.WATCHING_ID, Notifier.watching(this), ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
            } else {
                startForeground(Notifier.WATCHING_ID, Notifier.watching(this))
            }
        }
        // Android may refuse a foreground start from the background (e.g. a sticky
        // restart); the app starts it again when it next opens.
        if (started.isFailure) {
            stopSelf()
            return START_NOT_STICKY
        }
        DaemonConnection.shared(this).hold(HOLDER)
        return START_STICKY
    }

    override fun onDestroy() {
        DaemonConnection.shared(this).release(HOLDER)
        super.onDestroy()
    }

    companion object {
        private const val HOLDER = "service"

        /** Start or stop it to match the setting. Call while the app is visible: a
         *  foreground service can't be started from the background. */
        fun sync(context: Context) {
            val intent = Intent(context, WatchService::class.java)
            if (Notifier.enabled(context)) runCatching { context.startForegroundService(intent) }
            else context.stopService(intent)
        }
    }
}
