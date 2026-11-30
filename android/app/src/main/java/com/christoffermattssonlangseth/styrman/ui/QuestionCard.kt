// Claude's multiple-choice question (its AskUserQuestion tool), answered from the phone:
// the questions and their options, as Claude shows them in the terminal. The answer goes
// back as `answer:{question: label}`; styrd hands it to Claude as the tool's `answers`.

package com.christoffermattssonlangseth.styrman.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.CheckBox
import androidx.compose.material.icons.filled.CheckBoxOutlineBlank
import androidx.compose.material.icons.filled.QuestionAnswer
import androidx.compose.material.icons.filled.RadioButtonChecked
import androidx.compose.material.icons.filled.RadioButtonUnchecked
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.christoffermattssonlangseth.styrman.TimelineItem
import com.christoffermattssonlangseth.styrman.str
import kotlinx.coroutines.delay
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.jsonObject

/** One of the questions in an AskUserQuestion call. */
data class AgentQuestion(
    val question: String,
    val header: String?,
    val multiSelect: Boolean,
    val options: List<Option>,
) {
    data class Option(val label: String, val description: String?)

    companion object {
        /** The questions in an AskUserQuestion call's input. */
        fun all(input: JsonElement): List<AgentQuestion> {
            val qs = (input as? JsonObject)?.get("questions") as? JsonArray ?: return emptyList()
            return qs.mapNotNull { el ->
                val q = el as? JsonObject ?: return@mapNotNull null
                val text = q.str("question")?.takeIf { it.isNotEmpty() } ?: return@mapNotNull null
                val options = (q["options"] as? JsonArray).orEmpty().mapNotNull { o ->
                    val obj = o as? JsonObject ?: return@mapNotNull null
                    obj.str("label")?.let { Option(it, obj.str("description")) }
                }
                val multi = (q["multiSelect"] as? JsonPrimitive)?.booleanOrNull ?: false
                AgentQuestion(text, q.str("header"), multi, options)
            }
        }

        /** The option the phone sends: `answer:` and a JSON object, question → answer
         *  (several picks joined with ", ", as Claude's own dialog does). */
        fun option(answers: Map<String, String>): String? {
            if (answers.isEmpty()) return null
            val obj = JsonObject(answers.toSortedMap().mapValues { JsonPrimitive(it.value) })
            return "answer:$obj"
        }

        /** The answers in a sent option, for showing what was picked. */
        fun answers(option: String): Map<String, String>? {
            if (!option.startsWith("answer:")) return null
            val obj = runCatching {
                com.christoffermattssonlangseth.styrman.json.parseToJsonElement(option.removePrefix("answer:")).jsonObject
            }.getOrNull() ?: return null
            return obj.mapNotNull { (k, v) -> (v as? JsonPrimitive)?.takeIf { it.isString }?.let { k to it.content } }.toMap()
        }

        /** Question → answer, for the questions answered so far: picked labels in option
         *  order, or the typed text (added to the picks for a multi-select question). */
        fun collect(questions: List<AgentQuestion>, picked: Map<Int, Set<Int>>, other: Map<Int, String>): Map<String, String> {
            val out = LinkedHashMap<String, String>()
            questions.forEachIndexed { i, q ->
                var parts = picked[i].orEmpty().sorted().mapNotNull { q.options.getOrNull(it)?.label }
                val typed = other[i].orEmpty().trim()
                if (typed.isNotEmpty()) parts = if (q.multiSelect) parts + typed else listOf(typed)
                if (parts.isNotEmpty()) out[q.question] = parts.joinToString(", ")
            }
            return out
        }
    }
}

/** Claude asks: each question with its options (radio or checkboxes) and a "Something
 *  else…" field. One single-choice question goes as soon as it's tapped. */
@Composable
fun QuestionCard(
    item: TimelineItem.Permission,
    canAnswer: Boolean,
    connected: Boolean,
    isStillOpen: () -> Boolean,
    pinned: Boolean = false,
    answer: (String, String) -> Boolean,
) {
    val questions = remember(item.request) { AgentQuestion.all(item.tool.input) }
    val picked = remember(item.request) { mutableStateMapOf<Int, Set<Int>>() }
    val other = remember(item.request) { mutableStateMapOf<Int, String>() }
    var sending by remember(item.request) { mutableStateOf(false) }
    // The card closes when the Mac reports the answer. If it hasn't after 10 s, unlock it.
    LaunchedEffect(sending) { if (sending) { delay(10_000); if (isStillOpen()) sending = false } }
    val oneTap = questions.size == 1 && !questions[0].multiSelect
    val attention = attentionColor()
    val grey = MaterialTheme.colorScheme.onSurfaceVariant

    fun send() {
        if (sending) return
        val option = AgentQuestion.option(AgentQuestion.collect(questions, picked, other)) ?: return
        if (answer(item.request, option)) sending = true
    }

    Column(
        Modifier.fillMaxWidth()
            .background(if (item.isOpen) attention.copy(alpha = 0.08f) else Color.Transparent, RoundedCornerShape(14.dp))
            .border(1.dp, if (item.isOpen) attention.copy(alpha = 0.6f) else MaterialTheme.colorScheme.outlineVariant, RoundedCornerShape(14.dp))
            .padding(14.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            Icon(Icons.Filled.QuestionAnswer, null, tint = attention, modifier = Modifier.size(16.dp))
            Text(if (item.isOpen) "Claude asks" else "Question", fontWeight = FontWeight.SemiBold,
                color = if (item.isOpen) MaterialTheme.colorScheme.onSurface else grey, modifier = Modifier.weight(1f))
            if (pinned && item.isOpen) Text("or answer in the terminal", style = MaterialTheme.typography.labelSmall, color = grey)
        }
        if (item.isOpen) {
            // As tall as it needs; pinned above the message box, it scrolls past 420.
            Column(
                (if (pinned) Modifier.heightIn(max = 420.dp).verticalScroll(rememberScrollState()) else Modifier),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                questions.forEachIndexed { i, q ->
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        q.header?.takeIf { it.isNotEmpty() }?.let {
                            Text(it.uppercase(), style = MaterialTheme.typography.labelSmall, fontWeight = FontWeight.SemiBold, color = grey)
                        }
                        SelectionContainer { Text(q.question, style = MaterialTheme.typography.bodyMedium) }
                        if (q.multiSelect) Text("Pick any", style = MaterialTheme.typography.labelSmall, color = grey)
                        q.options.forEachIndexed { j, o ->
                            val on = j in picked[i].orEmpty()
                            Row(
                                Modifier.fillMaxWidth()
                                    .background(if (on) Palette.accent.copy(alpha = 0.12f) else MaterialTheme.colorScheme.surfaceVariant, RoundedCornerShape(12.dp))
                                    .clickable(enabled = canAnswer && !sending) {
                                        if (q.multiSelect) {
                                            val cur = picked[i].orEmpty()
                                            picked[i] = if (on) cur - j else cur + j
                                        } else {
                                            picked[i] = setOf(j)
                                            other.remove(i)
                                            if (oneTap) send()
                                        }
                                    }
                                    .padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.Top,
                            ) {
                                Icon(
                                    when {
                                        q.multiSelect && on -> Icons.Filled.CheckBox
                                        q.multiSelect -> Icons.Filled.CheckBoxOutlineBlank
                                        on -> Icons.Filled.RadioButtonChecked
                                        else -> Icons.Filled.RadioButtonUnchecked
                                    },
                                    null, tint = if (on) Palette.accent else grey, modifier = Modifier.size(20.dp),
                                )
                                Spacer(Modifier.width(10.dp))
                                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                    Text(o.label, fontWeight = FontWeight.SemiBold, style = MaterialTheme.typography.bodyMedium)
                                    o.description?.takeIf { it.isNotEmpty() }?.let {
                                        Text(it, style = MaterialTheme.typography.bodySmall, color = grey)
                                    }
                                }
                                if (sending && on && oneTap) CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 2.dp)
                            }
                        }
                        OutlinedTextField(
                            value = other[i].orEmpty(),
                            onValueChange = { other[i] = it },
                            placeholder = { Text("Something else…") },
                            enabled = canAnswer && !sending,
                            modifier = Modifier.fillMaxWidth(),
                            shape = RoundedCornerShape(12.dp),
                            keyboardOptions = KeyboardOptions(imeAction = if (oneTap) ImeAction.Send else ImeAction.Default),
                            keyboardActions = KeyboardActions(onSend = { if (oneTap && other[i].orEmpty().isNotBlank()) send() }),
                        )
                    }
                }
            }
            if (!canAnswer) {
                Text(if (connected) "Checking whether this question is still open…" else "Reconnect to answer from this phone.",
                    style = MaterialTheme.typography.bodySmall, color = grey)
            } else if (!oneTap) {
                val ready = AgentQuestion.collect(questions, picked, other).size >= questions.size
                Button(onClick = { send() }, enabled = !sending && ready, modifier = Modifier.fillMaxWidth()) {
                    if (sending) { CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 2.dp); Spacer(Modifier.width(8.dp)) }
                    Text("Send answers", fontWeight = FontWeight.SemiBold)
                }
            }
        } else {
            Answered(item, questions)
        }
    }
}

/** What was picked (read back from the option sent), or how the question closed. */
@Composable
private fun Answered(item: TimelineItem.Permission, questions: List<AgentQuestion>) {
    val grey = MaterialTheme.colorScheme.onSurfaceVariant
    val given = item.resolvedOption?.let { AgentQuestion.answers(it) }.orEmpty()
    if (given.isNotEmpty()) {
        Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
            questions.filter { it.question in given }.forEach { q ->
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(q.question, style = MaterialTheme.typography.bodySmall, color = grey, maxLines = 2, overflow = TextOverflow.Ellipsis)
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        Icon(Icons.Filled.Check, null, modifier = Modifier.size(14.dp))
                        Text(given[q.question].orEmpty(), fontWeight = FontWeight.Medium)
                    }
                }
            }
            Text("Answered on the phone", style = MaterialTheme.typography.labelSmall, color = grey)
        }
    } else {
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            questions.firstOrNull()?.let {
                Text(it.question, style = MaterialTheme.typography.bodySmall, color = grey, maxLines = 3, overflow = TextOverflow.Ellipsis)
            }
            item.resolution?.let { text ->
                Text(
                    if (text == com.christoffermattssonlangseth.styrman.SessionTimeline.TIMED_OUT)
                        "Not answered on the phone in time: Claude asks in the terminal" else text,
                    style = MaterialTheme.typography.bodySmall, color = grey,
                )
            }
        }
    }
}
