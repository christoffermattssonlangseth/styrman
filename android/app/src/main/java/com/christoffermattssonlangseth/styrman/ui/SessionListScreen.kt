package com.christoffermattssonlangseth.styrman.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.BarChart
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SwipeToDismissBox
import androidx.compose.material3.SwipeToDismissBoxValue
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.rememberSwipeToDismissBoxState
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.PlayCircle
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.runtime.getValue
import androidx.compose.runtime.setValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.material.icons.filled.Download
import com.christoffermattssonlangseth.styrman.Update
import com.christoffermattssonlangseth.styrman.Updates
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.christoffermattssonlangseth.styrman.DaemonConnection
import com.christoffermattssonlangseth.styrman.Machines
import com.christoffermattssonlangseth.styrman.SessionStatus
import com.christoffermattssonlangseth.styrman.SessionSummary

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SessionListScreen(
    machines: Machines,
    onOpen: (String) -> Unit,
    onUsage: () -> Unit,
    onSettings: () -> Unit,
    onNewSession: () -> Unit,
    onDemo: () -> Unit,
) {
    var menu by remember { mutableStateOf(false) }
    val demo = machines.demo != null
    val sessions = machines.sessions
    // Busy agents first, then the ones waiting for you.
    val groups = listOf(
        "Working" to sessions.filter { it.status == SessionStatus.Working },
        "Needs you" to sessions.filter { it.status in setOf(SessionStatus.NeedsApproval, SessionStatus.Waiting, SessionStatus.Error) },
        "Done" to sessions.filter { it.status == SessionStatus.Done || it.status == SessionStatus.Unknown },
    ).filter { it.second.isNotEmpty() }
    val connected = machines.all.any { it.state == DaemonConnection.State.Connected }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Styrman") },
                actions = {
                    IconButton(onClick = onNewSession, enabled = connected && !demo) { Icon(Icons.Filled.Add, "New session") }
                    IconButton(onClick = onUsage, enabled = !demo) { Icon(Icons.Filled.BarChart, "Usage") }
                    IconButton(onClick = onSettings) { Icon(Icons.Filled.Settings, "Settings") }
                    if (!demo) Box {
                        IconButton(onClick = { menu = true }) { Icon(Icons.Filled.MoreVert, "More") }
                        DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                            DropdownMenuItem(
                                text = { Text("Try a demo") },
                                leadingIcon = { Icon(Icons.Filled.PlayCircle, null) },
                                onClick = { menu = false; onDemo() },
                            )
                        }
                    }
                },
            )
        },
    ) { pad ->
        PullToRefreshBox(isRefreshing = false, onRefresh = { machines.refresh() }, modifier = Modifier.padding(pad)) {
            LazyColumn(Modifier.fillMaxSize()) {
                Updates.available?.takeIf { !demo }?.let { u -> item { UpdateRow(u) } }
                machines.all.forEach { c ->
                    connectionBanner(c)?.let { banner -> item { banner() } }
                    c.warnings.forEach { w -> item { Notice(if (machines.several) "${c.host}: $w" else w) } }
                }
                if (sessions.isEmpty() && connected) {
                    item {
                        Column(Modifier.fillMaxWidth().padding(32.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                            Text("No shared sessions", style = MaterialTheme.typography.titleMedium)
                            Text(
                                "Type /styr in Claude Code, Codex or agy on your Mac, or tap + to start one.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }
                groups.forEach { (title, list) ->
                    item {
                        Text(
                            title,
                            style = MaterialTheme.typography.labelLarge,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(start = 16.dp, top = 16.dp, bottom = 4.dp),
                        )
                    }
                    items(list, key = { it.id }) { s ->
                        machines.connection(s.id)?.let { SwipeRow(it, s, machines.machineName(s.id), onOpen) }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SwipeRow(connection: DaemonConnection, s: SessionSummary, machine: String?, onOpen: (String) -> Unit) {
    val state = rememberSwipeToDismissBoxState(confirmValueChange = {
        if (it == SwipeToDismissBoxValue.EndToStart) { connection.stopSharing(s.id); true } else false
    })
    SwipeToDismissBox(
        state = state,
        enableDismissFromStartToEnd = false,
        backgroundContent = {
            Box(Modifier.fillMaxSize().padding(16.dp), contentAlignment = Alignment.CenterEnd) {
                Text(if (s.status == SessionStatus.Done) "Remove" else "Stop sharing", color = MaterialTheme.colorScheme.error)
            }
        },
    ) {
        Row(
            Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surface)
                .clickable { onOpen(s.id) }
                .padding(start = 18.dp, end = 16.dp, top = 12.dp, bottom = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            AgentAvatar(s.agent)
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f)) {
                Text(s.name ?: s.repoName, fontWeight = FontWeight.SemiBold, maxLines = 1, overflow = TextOverflow.Ellipsis)
                // What it's about: its title (first message), else what it last did, as on iOS.
                val subtitle = listOfNotNull(s.agent.displayName, machine, s.title?.takeIf { it.isNotBlank() } ?: s.activity).joinToString(" · ")
                Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            StatusChip(s.status)
        }
        HorizontalDivider()
    }
}

private fun connectionBanner(c: DaemonConnection): (@Composable () -> Unit)? = when (val s = c.state) {
    DaemonConnection.State.Connected -> null
    DaemonConnection.State.Connecting -> { { Notice("Connecting to ${c.host.ifEmpty { "your Mac" }}…") } }
    is DaemonConnection.State.Offline -> { { Notice("${s.why}. Is Tailscale on? Pull to retry.") } }
    DaemonConnection.State.Unauthorized -> { { Notice("This phone isn't paired with the Mac any more. Open Settings › Forget this Mac, then pair again.") } }
    DaemonConnection.State.Unpaired -> null
}

@Composable
fun Notice(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
    )
}

/** A newer Styrman is out: tap to download it (Android then offers to install it). */
@Composable
fun UpdateRow(u: Update) {
    val uri = LocalUriHandler.current
    Row(
        Modifier.fillMaxWidth().clickable { uri.openUri(u.apkUrl) }.padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text("Update available", fontWeight = FontWeight.SemiBold)
            Text("Styrman ${u.version}. Tap to download it.", style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Icon(Icons.Filled.Download, null, tint = MaterialTheme.colorScheme.primary)
    }
    HorizontalDivider()
}
