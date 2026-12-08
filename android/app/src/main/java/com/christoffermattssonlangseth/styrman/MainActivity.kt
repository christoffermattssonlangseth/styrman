package com.christoffermattssonlangseth.styrman

import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.mutableStateOf
import com.christoffermattssonlangseth.styrman.ui.StyrmanApp
import com.christoffermattssonlangseth.styrman.ui.StyrmanTheme

class MainActivity : ComponentActivity() {
    private lateinit var connection: DaemonConnection
    private lateinit var speaker: Speaker
    /** A pairing link the app was opened with (scanned QR code). */
    private val incomingLink = mutableStateOf<PairingLink?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        connection = DaemonConnection.shared(this)
        speaker = Speaker(applicationContext)
        Notifier.channels(this)
        handle(intent)
        setContent {
            StyrmanTheme {
                StyrmanApp(connection, speaker, incomingLink.value) { incomingLink.value = null }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handle(intent)
    }

    private fun handle(intent: Intent?) {
        intent?.data?.asPairingLink()?.let { incomingLink.value = it }
        // Tapped a notification: open that session.
        intent?.getStringExtra(Notifier.EXTRA_SESSION)?.let {
            intent.removeExtra(Notifier.EXTRA_SESSION)
            connection.requestedSession = it
        }
    }

    // Connected while visible, like the iOS app; in the background only while
    // WatchService (the notification setting) holds the connection too.
    override fun onStart() {
        super.onStart()
        connection.hold(DaemonConnection.APP)
        if (connection.credentials != null) {
            PushTokens.refresh(applicationContext) { connection.updatePushToken(it) }
        }
        WatchService.sync(this)
    }

    override fun onStop() {
        super.onStop()
        connection.release(DaemonConnection.APP)
    }

    override fun onDestroy() {
        speaker.shutdown()
        super.onDestroy()
    }
}
