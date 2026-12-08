package com.christoffermattssonlangseth.styrman

import kotlinx.serialization.json.Json
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PushTest {
    @Test
    fun registerPushEncodesFcmContract() {
        val encoded = ClientMsg.registerPush("fcm-tok-123")
        assertEquals(
            Json.parseToJsonElement("""{"type":"register_push","token":"fcm-tok-123","env":"production","platform":"fcm"}"""),
            encoded,
        )
    }

    @Test
    fun payloadMapsCategoriesToChannels() {
        fun channel(cat: String) = PushPayload.from(mapOf("category" to cat)).channelId
        assertEquals(Notifier.CHANNEL_APPROVALS, channel("PERMISSION"))
        assertEquals(Notifier.CHANNEL_APPROVALS, channel("PERMISSION_ACT"))
        assertEquals(Notifier.CHANNEL_APPROVALS, channel("PERMISSION_ACT_ALWAYS"))
        assertEquals(Notifier.CHANNEL_QUESTIONS, channel("QUESTION"))
        assertEquals(Notifier.CHANNEL_FINISHED, channel("TURN"))
        assertEquals(Notifier.CHANNEL_FINISHED, channel("TURN_FAILED"))
        assertEquals(Notifier.CHANNEL_FINISHED, channel("TURN_REPLY"))
        assertEquals(Notifier.CHANNEL_FINISHED, channel("TURN_STEPS_1"))
        assertEquals(Notifier.CHANNEL_OTHER, channel("SHARED"))
        assertEquals(Notifier.CHANNEL_OTHER, channel("ADMIN"))
        assertEquals(Notifier.CHANNEL_OTHER, channel("DECK"))
        assertEquals(Notifier.CHANNEL_OTHER, channel("FUTURE_CAT"))
    }

    @Test
    fun permissionNotificationWithAllowOnceAndDeny() {
        val payload = PushPayload.from(
            mapOf(
                "title" to "Codex · beacon",
                "body" to "Needs your approval",
                "category" to "PERMISSION",
                "session" to "s-1",
                "request" to "r-1",
                "machine" to "mac-a",
            ),
        )
        val details = QuickAnswer.parseDetails(
            """{"open":true,"agent":"Codex","repo":"beacon","text":"cargo test",
               "options":[
                 {"id":"allow-once","kind":"allow_once","label":"Allow once"},
                 {"id":"allow-always","kind":"allow_always","label":"Always allow"},
                 {"id":"deny","kind":"reject_once","label":"Deny"}
               ]}""",
        )!!
        val brief = QuickAnswer.parseBrief(
            """{"agent":"Codex","repo":"beacon","asked":"Run the reconnect tests","line":null,"status":"needs_approval","accepts_prompts":true}""",
        )!!

        val spec = PushNotificationBuilder.build(payload, details, brief, resolvedMachine = "dev-a")
        assertEquals("Codex · beacon", spec.title)
        assertEquals("“Run the reconnect tests”\nNeeds approval: cargo test", spec.body)
        assertEquals(Notifier.CHANNEL_APPROVALS, spec.channelId)
        assertEquals("dev-a", spec.machine)
        assertEquals(
            listOf(
                PushAction("Allow once", "allow-once", isReject = false),
                PushAction("Deny", "deny", isReject = true),
            ),
            spec.actions,
        )
    }

    @Test
    fun permissionNotificationWithAllowAlwaysOnly() {
        val payload = PushPayload.from(
            mapOf(
                "title" to "agy · harbor",
                "body" to "Needs your approval",
                "category" to "PERMISSION",
                "session" to "s-2",
                "request" to "r-2",
            ),
        )
        val details = QuickAnswer.parseDetails(
            """{"open":true,"agent":"agy","repo":"harbor","text":"Do you trust this folder?",
               "options":[
                 {"id":"opt-0","kind":"allow_always","label":"Yes, trust this folder"},
                 {"id":"opt-1","kind":"reject_once","label":"No"}
               ]}""",
        )!!

        val spec = PushNotificationBuilder.build(payload, details, brief = null)
        assertEquals("agy · harbor", spec.title)
        assertEquals("Needs your approval\nDo you trust this folder?", spec.body)
        assertEquals(
            listOf(
                PushAction("Allow always", "opt-0", isReject = false),
                PushAction("Deny", "opt-1", isReject = true),
            ),
            spec.actions,
        )
    }

    @Test
    fun permissionNotificationFallsBackWhenUnreachableOrClosed() {
        val payload = PushPayload.from(
            mapOf(
                "title" to "Claude · styrman",
                "body" to "Needs your approval",
                "category" to "PERMISSION",
                "session" to "s-3",
                "request" to "r-3",
                "machine" to "mac-b",
            ),
        )
        val unreachable = PushNotificationBuilder.build(payload, details = null, brief = null)
        assertEquals("Claude · styrman", unreachable.title)
        assertEquals("Needs your approval", unreachable.body)
        assertTrue(unreachable.actions.isEmpty())
        assertEquals("mac-b", unreachable.machine)

        val closedDetails = QuickAnswer.parseDetails(
            """{"open":false,"agent":"Claude","repo":"styrman","text":"rm -rf /tmp/x",
               "options":[{"id":"a","kind":"allow_once","label":"Allow"}]}""",
        )!!
        val closed = PushNotificationBuilder.build(payload, details = closedDetails, brief = null)
        assertTrue(closed.actions.isEmpty())
        assertFalse(closed.body.isEmpty())
    }

    @Test
    fun turnNotificationEnrichesWithBriefLine() {
        val payload = PushPayload.from(
            mapOf(
                "title" to "Claude · harbor",
                "body" to "Finished",
                "category" to "TURN",
                "session" to "s-4",
            ),
        )
        val brief = QuickAnswer.parseBrief(
            """{"agent":"Claude","repo":"harbor","asked":null,"line":"All 12 tests pass.","status":"waiting","accepts_prompts":true}""",
        )!!
        val spec = PushNotificationBuilder.build(payload, details = null, brief = brief)
        assertEquals("Claude · harbor", spec.title)
        assertEquals("All 12 tests pass.", spec.body)
        assertEquals(Notifier.CHANNEL_FINISHED, spec.channelId)
        assertNull(spec.request)
    }

    @Test
    fun noButtonsWithoutADeny() {
        val payload = PushPayload.from(mapOf("category" to "PERMISSION", "session" to "s", "request" to "r"))
        val details = QuickAnswer.parseDetails(
            """{"open":true,"agent":"Codex","repo":"x","text":"ls","options":[{"id":"a","kind":"allow_once","label":"Yes"}]}""",
        )!!
        assertTrue(PushNotificationBuilder.build(payload, details).actions.isEmpty())
    }

    @Test
    fun pushPicksTheMacItNames() {
        val a = Credentials("wss://a/ws", "t", "dev-a", "Studio")
        val b = Credentials("wss://b/ws", "t", "dev-b", "Laptop")
        assertEquals(b, namedMachine(listOf(a, b), "laptop"))
        assertEquals(a, namedMachine(listOf(a, b), "dev-a"))
        assertNull(namedMachine(listOf(a, b), "Other"))
        assertNull(namedMachine(listOf(a, b), null))
    }
}
