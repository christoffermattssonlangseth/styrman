package com.christoffermattssonlangseth.styrman

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DemoTest {
    private val sent = ArrayList<ServerMsg>()
    private val waiting = ArrayList<() -> Unit>()
    private val mac = DemoMac(deliver = { sent += ServerMsg.parse(it) }, later = { _, f -> waiting += f })

    private fun events(session: String): List<EventKind> {
        sent.clear()
        mac.send(ClientMsg.subscribe(session, 0))
        return (sent.first() as ServerMsg.Events).events.map { it.kind }
    }

    @Test
    fun startsWithTheSameSessionsAsTheIPhoneDemo() {
        mac.start()
        assertEquals("Demo Mac", (sent[0] as ServerMsg.Hello).host)
        val sessions = (sent[1] as ServerMsg.Sessions).sessions
        assertEquals(listOf("demo-lead", "demo-tests", "demo-metrics", "demo-approval", "demo-question", "demo-done"), sessions.map { it.id })
        assertEquals(SessionStatus.NeedsApproval, sessions.first { it.id == "demo-approval" }.status)
        assertEquals(AgentKind.Antigravity, sessions.first { it.id == "demo-done" }.agent)
        val asked = events("demo-approval").filterIsInstance<EventKind.PermissionRequested>().single()
        assertEquals("demo-cargo-test", asked.request)
    }

    @Test
    fun allowingAnswersWithACannedReply() {
        mac.start()
        events("demo-approval")
        sent.clear()
        assertTrue(mac.send(ClientMsg.resolvePermission("demo-approval", "demo-cargo-test", "allow-once")))
        assertTrue(sent.any { it is ServerMsg.EventMsg && it.event.kind is EventKind.PermissionResolved })
        assertEquals(SessionStatus.Waiting, sent.filterIsInstance<ServerMsg.SessionUpdated>().single().session.status)
        val reply = sent.mapNotNull { ((it as? ServerMsg.EventMsg)?.event?.kind as? EventKind.AssistantMessage)?.text }.last()
        assertEquals("The demo test run passed all three reconnect tests.", reply)
    }

    @Test
    fun aMessageGetsAReplyLater() {
        mac.start()
        events("demo-lead")
        sent.clear()
        assertTrue(mac.send(ClientMsg.sendPrompt("demo-lead", "Also log the attempts", "p1")))
        assertEquals("p1", (sent[0] as ServerMsg.PromptDelivered).id)
        val user = (sent[1] as ServerMsg.EventMsg).event.kind as EventKind.UserMessage
        assertEquals("p1", user.promptId)
        waiting.single()()
        val reply = ((sent.last() as ServerMsg.EventMsg).event.kind as EventKind.AssistantMessage).text
        assertEquals("Thanks. I’ve added that to my notes for the next pass.", reply)
    }

    @Test
    fun whatTheDemoCantDoIsRefused() {
        mac.start()
        assertFalse(mac.send(ClientMsg.listFolders(null)))
        assertFalse(mac.send(ClientMsg.registerPush("t")))
    }
}
