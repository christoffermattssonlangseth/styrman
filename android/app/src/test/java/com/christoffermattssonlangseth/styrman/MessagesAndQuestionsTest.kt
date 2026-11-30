package com.christoffermattssonlangseth.styrman

import com.christoffermattssonlangseth.styrman.ui.AgentQuestion
import com.christoffermattssonlangseth.styrman.ui.PeerExchange
import com.christoffermattssonlangseth.styrman.ui.PeerNote
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Message ids end to end, Claude's questions, waits in the terminal and rounds of
 *  agents talking: the same rules as the iOS app. */
class MessagesAndQuestionsTest {
    private fun ev(seq: Long, kind: String, ms: Long = 0) = Event.parse(
        Json.parseToJsonElement("""{"session":"S","seq":$seq,"at_ms":$ms,"source":"hook","kind":$kind}""") as JsonObject,
    )

    private fun userMessage(seq: Long, text: String, fromPhone: Boolean, promptId: String? = null): Event {
        val from = if (fromPhone) "remote" else "terminal"
        val id = promptId?.let { ""","prompt_id":"$it"""" } ?: ""
        return ev(seq, """{"type":"user_message","text":${JsonPrimitive(text)},"origin":{"from":"$from"}$id}""")
    }

    // ---- wire ----

    @Test fun idsTravelBothWays() {
        val cmd = ClientMsg.sendPrompt("S", "hi", "A-1")
        assertEquals("send_prompt", cmd["command"]!!.jsonObject.str("type"))
        assertEquals("A-1", cmd["command"]!!.jsonObject.str("id"))
        assertNull("no id: none sent", ClientMsg.sendPrompt("S", "hi")["command"]!!.jsonObject["id"])

        assertEquals("A-1", (ServerMsg.parse("""{"type":"prompt_delivered","session":"S","text":"hi","id":"A-1"}""") as ServerMsg.PromptDelivered).id)
        assertEquals("A-1", (ServerMsg.parse("""{"type":"prompt_queued","session":"S","text":"hi","position":1,"id":"A-1"}""") as ServerMsg.PromptQueued).id)
        val err = ServerMsg.parse("""{"type":"error","message":"session ended","id":"A-1"}""") as ServerMsg.Error
        assertEquals("A-1", err.id)
        assertNull((ServerMsg.parse("""{"type":"error","message":"x"}""") as ServerMsg.Error).id)
        assertEquals("A-1", (userMessage(1, "hi", true, "A-1").kind as EventKind.UserMessage).promptId)
    }

    @Test fun keysArePressedByName() {
        val o = ClientMsg.pressKeys("S", listOf("up"))
        assertEquals("command", o.str("type"))
        assertEquals("S", o.str("session"))
        val cmd = o["command"]!!.jsonObject
        assertEquals("press_keys", cmd.str("type"))
        assertEquals(listOf("up"), cmd["keys"]!!.jsonArray.map { it.jsonPrimitive.content })
    }

    // ---- pending bubbles ----

    @Test fun theMacsAnswersMatchByIdFirst() {
        val t = SessionTimeline("S")
        val a = t.addPending("same")
        val b = t.addPending("same")
        t.markDelivered("same", b)
        assertEquals(listOf(false, true), t.pending.map { it.delivered })
        t.markQueued("same", a)
        assertEquals(listOf(true, false), t.pending.map { it.queued })
        // An id that's here but already delivered doesn't fall through to another bubble.
        t.markDelivered("same", b)
        assertEquals(listOf(false, true), t.pending.map { it.delivered })
        // No id (an older Mac): by text.
        t.markDelivered("same")
        assertEquals(listOf(true, true), t.pending.map { it.delivered })

        t.apply(listOf(userMessage(1, "same", true, b)))
        assertEquals(listOf(a), t.pending.map { it.id })
    }

    @Test fun aMessageMatchesByItsWords() {
        val t = SessionTimeline("S")
        t.addPending("fix  the\nbug please")
        t.addPending("other")
        // The agent rewrapped it; it came from the terminal side (the Mac lost track).
        t.apply(listOf(userMessage(1, "fix the bug\n  please", false)))
        assertEquals(listOf("other"), t.pending.map { it.text })
    }

    @Test fun aMessageFromThePhoneTakesTheOldestHandedOver() {
        val t = SessionTimeline("S")
        val first = t.addPending("one")
        val second = t.addPending("two")
        val third = t.addPending("three")
        t.markQueued("one", first)
        t.markDelivered("two", second)
        // From the terminal, unknown text: nothing goes.
        t.apply(listOf(userMessage(1, "something else", false)))
        assertEquals(3, t.pending.size)
        // From the phone, unknown text: the delivered one goes, then the queued one.
        t.apply(listOf(userMessage(2, "rewritten by a hook", true)))
        assertEquals(listOf(first, third), t.pending.map { it.id })
        t.apply(listOf(userMessage(3, "rewritten again", true)))
        assertEquals(listOf(third), t.pending.map { it.id })
        // Neither delivered nor queued: stays.
        t.apply(listOf(userMessage(4, "and again", true)))
        assertEquals(listOf(third), t.pending.map { it.id })
    }

    @Test fun aRefusedMessageSaysWhyAndCanBeDismissed() {
        val t = SessionTimeline("S")
        val id = t.addPending("hi")
        assertFalse("not this session's", t.markFailed("nope", "x"))
        assertTrue(t.markFailed(id, "the session has ended"))
        assertEquals("the session has ended", t.pending.single().failed)
        t.markUnconfirmed(id)
        assertFalse("failed isn't also unconfirmed", t.pending.single().unconfirmed)
        t.dismissUnconfirmed(id)
        assertTrue(t.pending.isEmpty())
    }

    @Test fun aBubbleHandedOverLongAgoCanBeDismissed() {
        val p = SessionTimeline.PendingPrompt("hi", sentMs = 0, delivered = true)
        assertFalse(p.stale(nowMs = 60_000))
        assertTrue(p.stale(nowMs = 60_001))
        assertFalse("not handed over yet", p.copy(delivered = false).stale(nowMs = 1_000_000))

        val t = SessionTimeline("S")
        val id = t.addPending("hi")
        t.markDelivered("hi", id)
        t.dismissUnconfirmed(id)
        assertEquals("just handed over: stays", 1, t.pending.size)
    }

    @Test fun retryTakesTheBubbleBack() {
        val t = SessionTimeline("S")
        val id = t.addPending("hi")
        assertEquals("hi", t.removePending(id)?.text)
        assertNull(t.removePending(id))
    }

    @Test fun pasteTagsAreStripped() {
        assertEquals("look at this:\nline 1\nline 2",
            SessionTimeline.withoutPasteTags("look at this:\n<pasted_content id=\"p1\">\nline 1\nline 2\n</pasted_content>"))
        // The closer may repeat the id.
        assertEquals("a\nb", SessionTimeline.withoutPasteTags("<pasted_content id=\"x9\">a\nb</pasted_content id=\"x9\">"))
        assertEquals("plain <b>text</b>", SessionTimeline.withoutPasteTags("plain <b>text</b>"))

        val t = SessionTimeline("S")
        t.addPending("see\nline")
        t.apply(listOf(userMessage(1, "see\n<pasted_content id=\"p1\">\nline\n</pasted_content>", true)))
        assertEquals("see\nline", (t.items.single() as TimelineItem.User).text)
        assertTrue("matched once the tags are gone", t.pending.isEmpty())
    }

    // ---- questions and terminal waits ----

    private val question = """{"type":"permission_requested","request":"q1",
        "tool":{"name":"AskUserQuestion","kind":"other","title":"Question","input":{"questions":[
          {"question":"Which database?","header":"DB","multiSelect":false,"options":[
            {"label":"Postgres","description":"The usual"},{"label":"SQLite"}]},
          {"question":"Which extras?","multiSelect":true,"options":[{"label":"Cache"},{"label":"Search"},{"label":"Queue"}]}
        ]}},
        "options":[{"id":"answer","kind":"allow_once","label":"Answer"}]}"""

    @Test fun aQuestionIsRecognisedAndRead() {
        val t = SessionTimeline("S")
        t.apply(listOf(ev(1, question)))
        val p = t.items.single() as TimelineItem.Permission
        assertTrue(p.isQuestion)
        assertFalse(p.isTerminalWait)
        val qs = AgentQuestion.all(p.tool.input)
        assertEquals(listOf("Which database?", "Which extras?"), qs.map { it.question })
        assertEquals("DB", qs[0].header)
        assertEquals(listOf(false, true), qs.map { it.multiSelect })
        assertEquals(AgentQuestion.Option("Postgres", "The usual"), qs[0].options[0])
        assertNull(qs[0].options[1].description)

        // Same tool without the answer option: an ordinary permission.
        val plain = p.copy(options = listOf(PermissionOption("allow", OptionKind.AllowOnce, "Yes")))
        assertFalse(plain.isQuestion)
    }

    @Test fun answersAreEncodedAndReadBack() {
        val qs = AgentQuestion.all(Json.parseToJsonElement(
            """{"questions":[{"question":"Which database?","options":[{"label":"Postgres"},{"label":"SQLite"}]},
               {"question":"Which extras?","multiSelect":true,"options":[{"label":"Cache"},{"label":"Search"},{"label":"Queue"}]}]}""",
        ))
        // Picks in option order, joined with ", "; typed text joins a multi-select, replaces a single one.
        val answers = AgentQuestion.collect(qs, mapOf(0 to setOf(1), 1 to setOf(2, 0)), mapOf(1 to " Mail ", 0 to ""))
        assertEquals(mapOf("Which database?" to "SQLite", "Which extras?" to "Cache, Queue, Mail"), answers)
        assertEquals(mapOf("Which database?" to "MySQL"), AgentQuestion.collect(qs, mapOf(0 to setOf(0)), mapOf(0 to "MySQL")))

        val option = AgentQuestion.option(answers)!!
        assertEquals("""answer:{"Which database?":"SQLite","Which extras?":"Cache, Queue, Mail"}""", option)
        assertEquals(answers, AgentQuestion.answers(option))
        assertNull(AgentQuestion.option(emptyMap()))
        assertNull(AgentQuestion.answers("allow"))
        assertNull(AgentQuestion.answers("answer:not json"))
    }

    @Test fun aResolvedQuestionKeepsWhatWasPicked() {
        val t = SessionTimeline("S")
        t.apply(listOf(
            ev(1, question),
            ev(2, """{"type":"permission_resolved","request":"q1","outcome":{"outcome":"selected","option":"answer:{\"Which database?\":\"SQLite\"}","kind":"allow_once"},"by":{"by":"phone","device":"d"}}"""),
        ))
        val p = t.items.single() as TimelineItem.Permission
        assertFalse(p.isOpen)
        assertEquals(mapOf("Which database?" to "SQLite"), AgentQuestion.answers(p.resolvedOption!!))
        assertEquals("Allowed on the phone", p.resolution)
    }

    @Test fun aWaitInTheTerminalIsRecognised() {
        val t = SessionTimeline("S")
        t.apply(listOf(ev(1, """{"type":"permission_requested","request":"w1",
            "tool":{"name":"terminal","kind":"other","title":"Waiting in the terminal","input":{"screen":"Trust this folder?\n❯ 1. Yes\n  2. No"}},
            "options":[]}""")))
        val p = t.items.single() as TimelineItem.Permission
        assertTrue(p.isTerminalWait)
        assertFalse(p.isQuestion)
        assertEquals("Trust this folder?\n❯ 1. Yes\n  2. No", p.screen)
        // A terminal request with options is a menu, answered as usual.
        assertFalse(p.copy(options = listOf(PermissionOption("1", OptionKind.AllowOnce, "Yes"))).isTerminalWait)
    }

    @Test fun resolutionsReadAsOnIos() {
        fun r(outcome: String, kind: OptionKind?, by: String) =
            SessionTimeline.resolutionText(EventKind.PermissionResolved("r", outcome, kind, by))
        assertEquals("Denied in the terminal", r("selected", OptionKind.RejectOnce, "terminal"))
        assertEquals("Answered elsewhere", r("selected", OptionKind.Other, "other_client"))
        assertEquals("Answered by Styrman", r("cancelled", null, "daemon"))
        assertEquals("Not answered from the phone in time", r("timed_out", null, "daemon"))
        assertEquals(OptionKind.Other, OptionKind.of("something_new"))
    }

    // ---- agents talking, in rounds ----

    private fun x(id: String, atMin: Long, answer: String = "ok") =
        PeerExchange(id, "a$id", AgentKind.Codex, "app", "q", answer, atMin * 60_000)

    @Test fun aLongPauseStartsANewRound() {
        val rounds = PeerExchange.rounds(listOf(x("1", 0), x("2", 15), x("3", 35), x("4", 56), x("5", 70)))
        // 15 → 35 is exactly 20 minutes: same round. 35 → 56: a new one.
        assertEquals(listOf(listOf("1", "2", "3"), listOf("4", "5")), rounds.map { r -> r.map { it.id } })
        assertTrue(PeerExchange.rounds(emptyList()).isEmpty())
    }

    @Test fun aRoundEndsWithTheFirstLineOfItsLastReply() {
        assertEquals("Verdict: ship it", PeerExchange.gist(listOf(x("1", 0), x("2", 1, "\n## **Verdict:** ship it\n\nDetails…"))))
        assertEquals(110, PeerExchange.gist(listOf(x("1", 0, "y".repeat(300))))!!.length)
        assertNull(PeerExchange.gist(listOf(x("1", 0, "  \n"))))
        assertNull(PeerExchange.gist(emptyList()))
    }

    @Test fun exchangesKnowWhenTheReplyCame() {
        val t = SessionTimeline("S")
        t.apply(listOf(
            ev(1, """{"type":"notice","text":"Asked Codex (app): why?","level":"info"}""", ms = 1_000),
            ev(2, """{"type":"notice","text":"Codex (app) replied: because","level":"info"}""", ms = 5_000),
        ))
        assertEquals(5_000L, PeerNote.exchanges(t.items).single().atMs)
    }
}
