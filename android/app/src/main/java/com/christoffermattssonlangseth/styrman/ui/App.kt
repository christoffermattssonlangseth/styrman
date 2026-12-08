package com.christoffermattssonlangseth.styrman.ui

import android.Manifest
import android.os.Build
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.PlayCircle
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import com.christoffermattssonlangseth.styrman.Machines
import com.christoffermattssonlangseth.styrman.Nav
import com.christoffermattssonlangseth.styrman.Updates
import com.christoffermattssonlangseth.styrman.Notifier
import com.christoffermattssonlangseth.styrman.PairingLink
import com.christoffermattssonlangseth.styrman.PushTokens
import com.christoffermattssonlangseth.styrman.Speaker

/** Top-level navigation: pairing, the session list, a session, settings. */
@Composable
fun StyrmanApp(machines: Machines, speaker: Speaker, incomingLink: PairingLink?, consumeLink: () -> Unit) {
    // The open sessions, the top one shown; saved as one string so it survives rotation.
    var stack by rememberSaveable { mutableStateOf("") }
    val open = stack.split('\n').lastOrNull { it.isNotEmpty() }
    fun back() { stack = stack.substringBeforeLast('\n', "") }
    var usage by rememberSaveable { mutableStateOf(false) }
    var settings by remember { mutableStateOf(false) }
    var newSession by remember { mutableStateOf(false) }

    // A session started from this phone opens as soon as the Mac answers.
    var adding by remember { mutableStateOf(false) }
    LaunchedEffect(Nav.requestedSession) {
        Nav.requestedSession?.let { stack = it; Nav.requestedSession = null }
    }
    LaunchedEffect(Nav.pushedSession) {
        Nav.pushedSession?.let { if (it != open) stack = if (stack.isEmpty()) it else stack + "\n" + it }
        Nav.pushedSession = null
    }

    val paired = machines.paired
    val context = LocalContext.current
    val askNotifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) PushTokens.refresh(context.applicationContext) { machines.updatePushToken(it) }
    }
    LaunchedEffect(paired) {
        if (paired) {
            PushTokens.refresh(context.applicationContext) { machines.updatePushToken(it) }
            if (Build.VERSION.SDK_INT >= 33 && !Notifier.allowed(context) && !Notifier.hasAskedPermission(context)) {
                Notifier.markAskedPermission(context)
                askNotifications.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
    }
    val demo = machines.demo != null
    LaunchedEffect(demo) { if (!demo) Updates.check() }
    // A pairing link or "Pair your Mac" ends the demo.
    LaunchedEffect(incomingLink, adding) { if (incomingLink != null || adding) machines.endDemo() }
    Column(Modifier.fillMaxSize()) {
    if (demo) DemoBanner(onPair = { stack = ""; if (paired) adding = true else machines.endDemo() })
    Box(Modifier.weight(1f).let { if (demo) it.consumeWindowInsets(WindowInsets.statusBars) else it }) {
    when {
        (!paired && !demo) || incomingLink != null || adding -> {
            if (adding) BackHandler { adding = false }
            PairScreen(machines, incomingLink, adding = paired, onDemo = { machines.startDemo() },
                onDone = { consumeLink(); adding = false })
        }
        usage -> {
            BackHandler { usage = false }
            machines.current?.let { UsageScreen(it, onClose = { usage = false }) }
        }
        settings -> {
            BackHandler { settings = false }
            SettingsScreen(machines, speaker, onAddMachine = { adding = true }, onClose = { settings = false })
        }
        open != null -> {
            BackHandler { back() }
            // Keyed: opening a helper from a session starts its screen afresh.
            androidx.compose.runtime.key(open) { machines.connection(open)?.let { SessionScreen(it, speaker, open, onBack = { back() }) } }
        }
        else -> SessionListScreen(
            machines,
            onOpen = { stack = it },
            onUsage = { usage = true },
            onSettings = { settings = true },
            onNewSession = { newSession = true },
            onDemo = { stack = ""; machines.startDemo() },
        )
    }
    }
    }
    if (newSession) NewSessionSheet(machines, onDismiss = { newSession = false })
}

/** On top while the demo is on: what this is, and the way out. */
@Composable
private fun DemoBanner(onPair: () -> Unit) {
    Surface(color = MaterialTheme.colorScheme.secondaryContainer) {
        Row(
            Modifier.fillMaxWidth().statusBarsPadding().padding(horizontal = 16.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(Icons.Filled.PlayCircle, null, Modifier.size(18.dp))
            Spacer(Modifier.width(6.dp))
            Text("Demo", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
            Spacer(Modifier.width(8.dp))
            Text("Demo Mac", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.weight(1f))
            TextButton(onClick = onPair) { Text("Pair your Mac", fontWeight = FontWeight.SemiBold) }
        }
    }
}
