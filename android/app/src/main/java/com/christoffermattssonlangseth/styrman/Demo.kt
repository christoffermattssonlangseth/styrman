// Demo Mac: the app with sample sessions and no Mac, as on the iPhone ("Try a demo").
// It speaks the daemon's wire format to one DaemonConnection, entirely offline: no
// network, no push registration. Same content as ios/Styrman/Services/DemoConnection.swift.

package com.christoffermattssonlangseth.styrman

import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonArray
import kotlinx.serialization.json.putJsonObject

/** [deliver] gets each message the "Mac" sends; [later] runs something after a delay. */
class DemoMac(
    private val deliver: (String) -> Unit,
    private val later: (Long, () -> Unit) -> Unit,
    private val now: Long = System.currentTimeMillis(),
    private val replyDelayMs: Long = 1500,
) {
    private val sessions = LinkedHashMap<String, JsonObject>()
    private val events = HashMap<String, MutableList<JsonObject>>()
    private val subscribed = HashSet<String>()

    private class Seed(val id: String, val agent: String, val folder: String, val title: String,
                       val status: String, val activity: String, val lead: String?)

    fun start() {
        deliver(buildJsonObject { put("type", "hello"); put("host", HOST) }.toString())
        if (sessions.isEmpty()) seed()
        sendSessions()
    }

    private fun seed() {
        listOf(
            Seed("demo-lead", "claude", HARBOR, "Upload retries", "working", "Checking the retry cap", null),
            Seed("demo-tests", "codex", HARBOR, "Jitter tests", "working", "Testing delay bounds", "demo-lead"),
            Seed("demo-metrics", "antigravity", HARBOR, "Retry metrics", "waiting", "Added a counter for dropped uploads", "demo-lead"),
            Seed("demo-approval", "codex", BEACON, "Reconnect tests", "needs_approval", "Run cargo test", null),
            Seed("demo-question", "claude", BEACON, "Offline indicator", "needs_approval", "Choose when to show the offline banner", null),
            Seed("demo-done", "antigravity", HARBOR, "Release notes", "done", "Drafted the v0.4 changelog", null),
        ).forEachIndexed { i, s ->
            sessions[s.id] = session(s.id, s.agent, s.folder, s.title, s.status, now - 3_600_000, now - (i + 1) * 60_000L, s.lead, s.activity)
        }
        listOf(
            "demo-lead" to "Cap upload retries at five attempts and check that the delays stay below 15 seconds.",
            "demo-approval" to "Run the reconnect tests once the heartbeat change is ready.",
            "demo-question" to "Add a banner when Beacon loses its connection.",
            "demo-done" to "Draft the v0.4 release notes.",
        ).forEach { (id, text) -> emit(id, userMessage(text, null)) }
        reply("demo-lead", "Codex is testing the retry bounds. Agy added a counter for uploads that exhaust all five attempts.")
        reply("demo-approval", "I added tests for Wi-Fi handoffs and reconnect delays. Ready to run them.")
        emit("demo-approval", buildJsonObject {
            put("type", "permission_requested")
            put("request", "demo-cargo-test")
            putJsonObject("tool") {
                put("name", "Bash"); put("kind", "execute"); put("title", "Run cargo test")
                putJsonObject("input") { put("command", "cargo test") }
            }
            put("reason", "Verify the reconnect behavior.")
            putJsonArray("options") {
                add(option("allow-once", "allow_once", "Allow once"))
                add(option("deny", "reject_once", "Deny"))
            }
        })
        emit("demo-question", buildJsonObject {
            put("type", "permission_requested")
            put("request", "demo-banner-question")
            putJsonObject("tool") {
                put("name", "AskUserQuestion"); put("kind", "other"); put("title", "Offline indicator")
                putJsonObject("input") {
                    putJsonArray("questions") {
                        add(buildJsonObject {
                            put("question", "When should the offline banner appear?")
                            putJsonArray("options") {
                                add(buildJsonObject { put("label", "Immediately") })
                                add(buildJsonObject { put("label", "After 3 seconds") })
                            }
                        })
                    }
                }
            }
            putJsonArray("options") { add(option("answer", "other", "Answer")) }
        })
        reply("demo-done", """
            The v0.4 changelog now covers faster reconnects and clearer upload errors.

            Next:
            - Draft a short release announcement
            - Review the upgrade notes
        """.trimIndent())
    }

    /** A message from the app. False: the demo can't do that. */
    fun send(o: JsonObject): Boolean {
        when (o.str("type")) {
            "list_sessions" -> sendSessions()
            "subscribe" -> {
                val id = o.str("session") ?: return false
                val since = o.long("since_seq") ?: 0
                subscribed += id
                deliver(buildJsonObject {
                    put("type", "events"); put("session", id)
                    put("events", buildJsonArray { events[id].orEmpty().filter { (it.long("seq") ?: 0) > since }.forEach { add(it) } })
                }.toString())
                deliver(buildJsonObject { put("type", "subscribed"); put("session", id) }.toString())
            }
            "unsubscribe" -> o.str("session")?.let(subscribed::remove)
            "get_usage" -> {}
            "command" -> {
                val id = o.str("session") ?: return false
                val cmd = o.obj("command") ?: return false
                return when (cmd.str("type")) {
                    "send_prompt" -> { prompt(id, cmd.str("text") ?: "", cmd.str("id")); true }
                    "resolve_permission" -> resolve(id, cmd.str("request") ?: "", cmd.str("option") ?: "")
                    else -> false
                }
            }
            else -> return false
        }
        return true
    }

    private fun prompt(id: String, text: String, promptId: String?) {
        deliver(buildJsonObject {
            put("type", "prompt_delivered"); put("session", id); put("text", text); promptId?.let { put("id", it) }
        }.toString())
        emit(id, userMessage(text, promptId))
        later(replyDelayMs) { reply(id, "Thanks. I’ve added that to my notes for the next pass.") }
    }

    private fun resolve(id: String, request: String, option: String): Boolean {
        val asked = events[id].orEmpty().lastOrNull {
            it.obj("kind")?.str("type") == "permission_requested" && it.obj("kind")?.str("request") == request
        }?.obj("kind") ?: return false
        val kind = asked.arr("options").orEmpty().map { it as JsonObject }.firstOrNull { it.str("id") == option }?.str("kind")
            ?: if (option.startsWith("answer:")) "other" else return false
        emit(id, buildJsonObject {
            put("type", "permission_resolved"); put("request", request)
            putJsonObject("outcome") { put("outcome", "selected"); put("option", option); put("kind", kind) }
            putJsonObject("by") { put("by", "phone"); put("name", "Demo") }
        })
        sessions[id]?.let { s ->
            val updated = JsonObject(s + mapOf(
                "status" to kotlinx.serialization.json.JsonPrimitive("waiting"),
                "updated_ms" to kotlinx.serialization.json.JsonPrimitive(System.currentTimeMillis()),
            ))
            sessions[id] = updated
            deliver(buildJsonObject { put("type", "session_updated"); put("session", updated) }.toString())
        }
        reply(id, when (option) {
            "allow-once" -> "The demo test run passed all three reconnect tests."
            "deny" -> "Test run skipped. I’ll leave the tests ready for later."
            else -> "Got it. I’ll use that timing for the offline banner."
        })
        return true
    }

    private fun sendSessions() = deliver(buildJsonObject {
        put("type", "sessions")
        put("sessions", buildJsonArray { sessions.values.forEach { add(it) } })
    }.toString())

    private fun reply(id: String, text: String) = emit(id, buildJsonObject {
        put("type", "assistant_message"); put("message", java.util.UUID.randomUUID().toString()); put("text", text); put("mode", "full")
    })

    private fun emit(id: String, kind: JsonObject) {
        val list = events.getOrPut(id) { ArrayList() }
        val event = buildJsonObject {
            put("session", id); put("seq", list.size + 1L); put("at_ms", System.currentTimeMillis())
            put("source", sessions[id]?.str("agent") ?: "demo"); put("kind", kind)
        }
        list += event
        if (id in subscribed) deliver(buildJsonObject { put("type", "event"); put("event", event) }.toString())
    }

    private fun userMessage(text: String, promptId: String?) = buildJsonObject {
        put("type", "user_message"); put("text", text)
        putJsonObject("origin") { put("from", "remote") }
        promptId?.let { put("prompt_id", it) }
    }

    private fun option(id: String, kind: String, label: String) =
        buildJsonObject { put("id", id); put("kind", kind); put("label", label) }

    private fun session(id: String, agent: String, cwd: String, title: String, status: String,
                        created: Long, updated: Long, lead: String?, activity: String) = buildJsonObject {
        put("id", id); put("agent", agent); put("native_id", "native-$id"); put("cwd", cwd)
        put("name", title); put("title", title); put("shared", true); put("status", status)
        put("created_ms", created); put("updated_ms", updated); put("last_seq", 0)
        put("accepts_prompts", true); put("in_terminal_wrapper", false)
        lead?.let { put("helper_of", it) }
        put("preview", activity); put("activity", activity)
    }

    companion object {
        const val HOST = "Demo Mac"
        private const val HARBOR = "/Users/demo/harbor"
        private const val BEACON = "/Users/demo/beacon"
    }
}
