package com.christoffermattssonlangseth.styrman.ui

import android.Manifest
import android.speech.tts.Voice
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.PlayCircle
import androidx.compose.material.icons.filled.StopCircle
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.runtime.rememberCoroutineScope
import kotlinx.coroutines.launch
import com.christoffermattssonlangseth.styrman.BuildConfig
import com.christoffermattssonlangseth.styrman.Updates
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.christoffermattssonlangseth.styrman.AgentKind
import com.christoffermattssonlangseth.styrman.DaemonConnection
import com.christoffermattssonlangseth.styrman.Machines
import com.christoffermattssonlangseth.styrman.Notifier
import com.christoffermattssonlangseth.styrman.PushTokens
import com.christoffermattssonlangseth.styrman.WatchService
import com.christoffermattssonlangseth.styrman.Speaker

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SettingsScreen(machines: Machines, speaker: Speaker, onAddMachine: () -> Unit, onClose: () -> Unit) {
    var confirmForget by remember { mutableStateOf<DaemonConnection?>(null) }
    Scaffold(topBar = {
        TopAppBar(
            title = { Text("Settings") },
            navigationIcon = { IconButton(onClick = onClose) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") } },
        )
    }) { pad ->
        Column(
            Modifier.fillMaxSize().padding(pad).padding(16.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(if (machines.several) "Macs" else "Mac", style = MaterialTheme.typography.titleMedium)
            machines.all.forEach { connection ->
                Text("Name: ${connection.host.ifEmpty { "—" }}")
                Text("Status: " + when (val s = connection.state) {
                    DaemonConnection.State.Connected ->
                        if (connection.overLocalNetwork) "Connected over Wi-Fi (Tailscale unreachable)" else "Connected"
                    DaemonConnection.State.Connecting -> "Connecting"
                    is DaemonConnection.State.Offline -> "Offline"
                    DaemonConnection.State.Unauthorized -> "Not authorized"
                    DaemonConnection.State.Unpaired -> "Not paired"
                })
                if (connection.isDemo) TextButton(onClick = { machines.endDemo(); onClose() }) { Text("Leave the demo") }
                else TextButton(onClick = { confirmForget = connection }) {
                    Text(if (machines.several) "Forget ${connection.host}" else "Forget this Mac", color = MaterialTheme.colorScheme.error)
                }
            }
            if (machines.demo == null) TextButton(onClick = onAddMachine) { Text("Add a machine…") }
            Text("To revoke this phone from the Mac side, run `styr devices revoke`.", style = MaterialTheme.typography.bodySmall)
            HorizontalDivider()

            Text("Voice", style = MaterialTheme.typography.titleMedium)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text("Read replies aloud", Modifier.weight(1f))
                Switch(checked = speaker.autoRead, onCheckedChange = { speaker.updateAutoRead(it) })
            }
            speaker.agents.forEach { agent -> VoiceRow(speaker, agent) }
            Text(
                "Each agent reads its replies in its own voice. For more natural voices, install high-quality " +
                    "voices in Android Settings › Accessibility › Text-to-speech output (e.g. Google's speech services).",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            HorizontalDivider()
            NotificationSettings()
            HorizontalDivider()
            AboutSettings()
        }
    }
    confirmForget?.let { connection -> AlertDialog(
        onDismissRequest = { confirmForget = null },
        title = { Text("Forget ${connection.host}?") },
        confirmButton = { TextButton(onClick = { machines.forget(connection); confirmForget = null; onClose() }) { Text("Forget") } },
        dismissButton = { TextButton(onClick = { confirmForget = null }) { Text("Cancel") } },
    ) }
}

/** "Notify me in the background": a fallback to push, keeping the connection open in a
 *  foreground service (WatchService). */
@Composable
private fun NotificationSettings() {
    val context = LocalContext.current
    var on by remember { mutableStateOf(Notifier.enabled(context)) }
    var denied by remember { mutableStateOf(false) }
    fun set(value: Boolean) {
        Notifier.setEnabled(context, value)
        on = value
        WatchService.sync(context)
    }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        denied = !granted
        if (granted) set(true)
    }
    Text("Notifications", style = MaterialTheme.typography.titleMedium)
    Row(verticalAlignment = Alignment.CenterVertically) {
        Text("Notify me in the background", Modifier.weight(1f))
        Switch(checked = on, onCheckedChange = { want ->
            when {
                !want -> set(false)
                Notifier.allowed(context) -> { denied = false; set(true) }
                else -> ask.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        })
    }
    Text(
        if (denied) "Styrman isn't allowed to post notifications. Allow it in Android Settings › Apps › Styrman › Notifications."
        else if (PushTokens.isConfigured(context)) "Your Mac tells you through push notifications when a session needs " +
            "your approval or has finished. Turn this on only if they don't arrive: the app then keeps its connection " +
            "open, with a quiet notification while it does; this uses some battery."
        else "Tells you when a session needs your approval or has finished. This build has no push service, so the app " +
            "keeps its connection open instead, with a quiet notification while it does; this uses some battery.",
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
private fun VoiceRow(speaker: Speaker, agent: AgentKind) {
    var open by remember { mutableStateOf(false) }
    var version by remember { mutableIntStateOf(0) } // re-read the choice after picking
    val current = remember(version, speaker.voices) { speaker.voiceFor(agent) }
    val chosen = remember(version) { speaker.chosen(agent) }
    Row(verticalAlignment = Alignment.CenterVertically) {
        AgentBadge(agent)
        Spacer(Modifier.width(8.dp))
        Column(Modifier.weight(1f)) {
            TextButton(onClick = { open = true }) {
                Text(
                    (if (chosen == null) "Automatic" else "Chosen") + (current?.let { " (${label(it)})" } ?: ""),
                    fontWeight = FontWeight.Normal,
                )
            }
            DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
                DropdownMenuItem(text = { Text("Automatic") }, onClick = { speaker.choose(null, agent); version++; open = false; speaker.preview(agent) })
                speaker.voices.forEach { v ->
                    DropdownMenuItem(text = { Text(label(v)) }, onClick = { speaker.choose(v.name, agent); version++; open = false; speaker.preview(agent) })
                }
            }
        }
        val previewing = speaker.speakingId == "preview-${agent.wire}"
        IconButton(onClick = { if (previewing) speaker.stop() else speaker.preview(agent) }) {
            Icon(if (previewing) Icons.Filled.StopCircle else Icons.Filled.PlayCircle, "Preview ${agent.displayName}'s voice", tint = agentColor(agent))
        }
    }
}

private fun label(v: Voice): String {
    val q = when {
        v.quality >= Voice.QUALITY_VERY_HIGH -> " · Very high"
        v.quality >= Voice.QUALITY_HIGH -> " · High"
        else -> ""
    }
    return "${v.name}$q"
}

/** The version, and whether a newer release is out (released by link, not Google Play). */
@Composable
private fun AboutSettings() {
    val scope = rememberCoroutineScope()
    var checking by remember { mutableStateOf(false) }
    var checked by remember { mutableStateOf(false) }
    Text("About", style = MaterialTheme.typography.titleMedium)
    Text("Styrman ${BuildConfig.VERSION_NAME}" + if (BuildConfig.DEBUG) " (development build)" else "")
    val update = Updates.available
    when {
        update != null -> UpdateRow(update)
        BuildConfig.DEBUG -> {}
        else -> {
            TextButton(enabled = !checking, onClick = {
                checking = true
                scope.launch { Updates.check(force = true); checking = false; checked = true }
            }) { Text(if (checking) "Checking…" else "Check for updates") }
            if (checked) Text("This is the latest version.", style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}
