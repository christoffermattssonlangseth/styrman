package com.christoffermattssonlangseth.styrman.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.filled.Keyboard
import androidx.compose.material.icons.filled.Terminal
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import com.christoffermattssonlangseth.styrman.TimelineItem
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ZoomIn
import androidx.compose.material.icons.filled.ZoomOut
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.christoffermattssonlangseth.styrman.AgentKind
import com.christoffermattssonlangseth.styrman.DaemonConnection
import kotlinx.coroutines.delay

private val TerminalBackground = Color(0xFF121214)
private val TerminalText = Color(0xFFE6E6E6)

/** The agent's terminal on the Mac, live: what `styr` sees on screen, with keys to answer
 *  whatever waits there (menus, questions, setup screens). */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun TerminalDialog(connection: DaemonConnection, sessionId: String, agent: AgentKind, onDismiss: () -> Unit) {
    val screen = connection.screens[sessionId]
    var zoom by remember { mutableFloatStateOf(1f) }

    // Keep asking while it's open: the Mac stops sending 20 s after the last ask.
    LaunchedEffect(sessionId) {
        while (true) {
            connection.watchScreen(sessionId)
            delay(8_000)
        }
    }
    // A screen from an earlier look would pass for the current one.
    DisposableEffect(sessionId) { onDispose { connection.screens.remove(sessionId) } }

    FullScreenDialog(onDismiss) {
        Scaffold(
            containerColor = TerminalBackground,
            bottomBar = { TerminalKeys(connection, sessionId) },
            topBar = {
                TopAppBar(
                    title = { Text("Terminal") },
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = TerminalBackground,
                        titleContentColor = TerminalText,
                        navigationIconContentColor = TerminalText,
                        actionIconContentColor = TerminalText,
                    ),
                    navigationIcon = { IconButton(onClick = onDismiss) { Icon(Icons.Filled.Close, "Close") } },
                    actions = {
                        IconButton(onClick = { zoom = (zoom / 1.25f).coerceAtLeast(0.6f) }) { Icon(Icons.Filled.ZoomOut, "Smaller text") }
                        IconButton(onClick = { zoom = (zoom * 1.25f).coerceAtMost(4f) }) { Icon(Icons.Filled.ZoomIn, "Larger text") }
                    },
                )
            },
        ) { pad ->
            BoxWithConstraints(Modifier.fillMaxSize().padding(pad).background(TerminalBackground)) {
                if (screen == null) {
                    Column(Modifier.align(Alignment.Center), horizontalAlignment = Alignment.CenterHorizontally) {
                        CircularProgressIndicator(color = agentColor(agent))
                        Spacer(Modifier.size(12.dp))
                        Text("Asking the Mac for the screen…", color = TerminalText)
                    }
                } else {
                    // Sized to fit the width at zoom 1: a monospaced character is about 0.6 of the font size wide.
                    val cols = maxOf(screen.cols, 20)
                    val fit = with(LocalDensity.current) { ((maxWidth - 16.dp) / (cols * 0.6f)).toSp() }
                    // Pinch to zoom, as on iOS (the buttons above do the same).
                    ScreenText(screen.text, (maxOf(fit.value, 5f) * zoom).sp, Modifier.pinchZoom { zoom = (zoom * it).coerceIn(0.6f, 4f) })
                }
            }
        }
    }
}

@Composable
private fun ScreenText(text: String, size: androidx.compose.ui.unit.TextUnit, modifier: Modifier = Modifier) {
    val vertical = rememberScrollState()
    var placed by remember { mutableStateOf(false) }
    // Open at the bottom, where the prompt and the latest output are.
    LaunchedEffect(vertical.maxValue) {
        if (!placed && vertical.maxValue > 0) { vertical.scrollTo(vertical.maxValue); placed = true }
    }
    Box(modifier.fillMaxSize().verticalScroll(vertical).horizontalScroll(rememberScrollState())) {
        SelectionContainer {
            Text(
                text.trim('\n'),
                color = TerminalText,
                fontFamily = Mono,
                fontSize = size,
                lineHeight = size * 1.2f,
                softWrap = false,
                modifier = Modifier.padding(8.dp),
            )
        }
    }
}

/** Two-finger pinch only: one finger still scrolls (and selects). */
private fun Modifier.pinchZoom(onZoom: (Float) -> Unit) = pointerInput(Unit) {
    awaitEachGesture {
        awaitFirstDown(requireUnconsumed = false)
        do {
            val event = awaitPointerEvent(PointerEventPass.Initial)
            if (event.changes.count { it.pressed } >= 2) {
                val z = event.calculateZoom()
                if (z != 1f) onZoom(z)
                event.changes.forEach { it.consume() }
            }
        } while (event.changes.any { it.pressed })
    }
}

/** Keys for the terminal view: enough to answer any menu or question. Each press is sent
 *  to the Mac, and the screen asked for again a moment later. */
@Composable
fun TerminalKeys(connection: DaemonConnection, sessionId: String) {
    val rows = listOf(
        listOf("esc" to "Esc", "tab" to "Tab", "up" to "↑", "down" to "↓", "left" to "←", "right" to "→", "enter" to "Enter"),
        listOf("1" to "1", "2" to "2", "3" to "3", "4" to "4", "5" to "5", "space" to "Space", "y" to "y", "n" to "n"),
    )
    val haptics = LocalHapticFeedback.current
    Column(
        Modifier.fillMaxWidth().background(Color(0xFF1F1F1F)).navigationBarsPadding().padding(horizontal = 8.dp, vertical = 10.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        rows.forEach { row ->
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                row.forEach { (key, label) ->
                    Box(
                        Modifier.weight(1f).heightIn(min = 40.dp)
                            .background(Color.White.copy(alpha = if (key == "enter") 0.22f else 0.1f), RoundedCornerShape(8.dp))
                            .clickable {
                                haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                connection.pressKeys(sessionId, listOf(key))
                            }
                            .semantics { contentDescription = spokenKey(key) },
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(label, color = Color.White, fontFamily = Mono, fontWeight = FontWeight.Medium, maxLines = 1,
                            fontSize = if (label.length > 3) 12.sp else 15.sp)
                    }
                }
            }
        }
    }
}

private fun spokenKey(key: String) = when (key) {
    "up" -> "Up arrow"
    "down" -> "Down arrow"
    "left" -> "Left arrow"
    "right" -> "Right arrow"
    "esc" -> "Escape"
    else -> key.replaceFirstChar { it.uppercase() }
}

/** The safety net: an agent waits in its terminal on something the app can't show as a
 *  card (a dialog no one taught Styrman). Shows the screen's text and opens the terminal,
 *  whose keys answer it. */
@Composable
fun TerminalWaitingCard(item: TimelineItem.Permission, connection: DaemonConnection, sessionId: String, agent: AgentKind) {
    var open by remember { mutableStateOf(false) }
    val attention = attentionColor()
    val grey = MaterialTheme.colorScheme.onSurfaceVariant
    Column(
        Modifier.fillMaxWidth()
            .background(if (item.isOpen) attention.copy(alpha = 0.08f) else Color.Transparent, RoundedCornerShape(14.dp))
            .border(1.dp, if (item.isOpen) attention.copy(alpha = 0.6f) else MaterialTheme.colorScheme.outlineVariant, RoundedCornerShape(14.dp))
            .padding(14.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            Icon(Icons.Filled.Terminal, null, tint = attention, modifier = Modifier.size(16.dp))
            Text(if (item.isOpen) "Waiting for you in the terminal" else "Was waiting in the terminal",
                fontWeight = FontWeight.SemiBold, color = if (item.isOpen) MaterialTheme.colorScheme.onSurface else grey)
        }
        if (item.isOpen) {
            Text(
                item.screen, fontFamily = Mono, style = MaterialTheme.typography.bodySmall, color = grey,
                maxLines = 12, overflow = TextOverflow.Ellipsis,
                modifier = Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surfaceContainerHighest, RoundedCornerShape(10.dp)).padding(10.dp),
            )
            Button(onClick = { open = true }, modifier = Modifier.fillMaxWidth()) {
                Icon(Icons.Filled.Keyboard, null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(8.dp))
                Text("Open terminal to answer", fontWeight = FontWeight.SemiBold)
            }
        } else item.resolution?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = grey) }
    }
    if (open) TerminalDialog(connection, sessionId, agent) { open = false }
}
