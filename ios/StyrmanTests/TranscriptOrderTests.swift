import Foundation
import Testing
@testable import Styrman

private func event(_ seq: UInt64, ms: Int64, source: String = "hook", _ kind: String) throws -> Event {
    let json = #"{"session":"S","seq":\#(seq),"at_ms":\#(ms),"source":"\#(source)","kind":\#(kind)}"#
    return try JSONDecoder().decode(Event.self, from: Data(json.utf8))
}

private let tool = #"{"type":"tool_call","call":"c1","tool":{"name":"Bash","kind":"execute","title":"Run `sleep 4`","input":{}},"status":"running"}"#

@Suite @MainActor struct TranscriptOrderTests {
    /// Claude announces a tool (hook) just before writing the text that came first;
    /// that text, read from the transcript, goes above the tool.
    @Test func transcriptTextGoesAboveAToolThatJustStarted() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([
            try event(1, ms: 1_000, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#),
            try event(2, ms: 2_000, tool),
            try event(3, ms: 2_800, source: "transcript",
                      #"{"type":"assistant_message","message":"m1","text":"Starting now.","mode":"final"}"#),
        ])
        let kinds = t.items.map { item -> String in
            switch item {
            case .user: "user"
            case .assistant: "assistant"
            case .tool: "tool"
            default: "other"
            }
        }
        #expect(kinds == ["user", "assistant", "tool"])
        // The tool still updates in place (its index moved).
        t.apply([try event(4, ms: 6_000, #"{"type":"tool_call","call":"c1","tool":{"name":"Bash","kind":"execute","title":"Run `sleep 4`","input":{}},"status":"completed"}"#)])
        guard case .tool(_, let done) = t.items[2] else { Issue.record("tool moved"); return }
        #expect(done.status == .completed)
        #expect(t.items.count == 3)
    }

    /// Text written well after a tool started (it ran a while) stays below it.
    @Test func laterTextStaysBelowAnOlderTool() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([
            try event(1, ms: 2_000, tool),
            try event(2, ms: 9_000, source: "transcript",
                      #"{"type":"assistant_message","message":"m1","text":"Found it.","mode":"final"}"#),
        ])
        guard case .assistant = t.items.last else { Issue.record("text should stay last"); return }
    }

    @Test func previewBecomesTheRecordedRowInBothLooks() throws {
        let t = SessionTimeline(sessionId: "S")
        t.showPreview("Lighthouses trace their origins")
        let live = try #require(t.conversationHistory.liveReply)
        let before = t.conversationHistory.rows.map(\.id)
        #expect(before == [live.id])
        #expect(t.textRows(working: true).map(\.id) == before)
        t.showPreview("Lighthouses trace their origins to antiquity, when")
        #expect(live.text.hasSuffix("when"))
        #expect(t.latestReply == nil, "only recorded replies trigger speech")

        let reply = "Lighthouses trace their origins to **antiquity**, when builders raised towers."
        t.apply([try event(1, ms: 5_000, source: "transcript",
                           #"{"type":"assistant_message","message":"m1","text":"\#(reply)","mode":"final"}"#)])
        let recorded = t.conversationHistory
        #expect(recorded.liveReply == nil)
        #expect(recorded.items == [.assistant(id: live.id, text: reply, at: Date(timeIntervalSince1970: 5))])
        #expect(recorded.rows.map(\.id) == before)
        #expect(t.textRows(working: true).map(\.id) == before)
        #expect(recorded.recordedIDs[live.id] == "1")
        #expect(t.latestReplyID == "1")

        t.showPreview("Lighthouses trace their origins to antiquity, when builders raised towers.")
        #expect(t.preview == nil, "no echo of what's already there")
    }

    // The incident export contains the event IDs and a reply excerpt, but no
    // user text or terminal frames. Use one shared excerpt for both text fields.
    private static let duplicateReplyTurn: [Event] = {
        let session = "78884703-7858-4d84-81f3-39fbf6974661"
        let turn = "57fb7591-67e5-492e-bed3-0d1463cf78cc"
        let reply = """
        Probably, yes. Two changes we made a few days ago could each show the same text twice:
        - **Text between steps:** we started keeping the short messages an agent writes between tool steps, so that nothing it wrote gets dropped. If the same text also comes in as the final reply, it can show up twice.
        - **Live text in place:** we made the live text turn into the finished message in the same spot. If the finished message arrives under a different ID than the live text, both can stay on screen.

        We fixed one such case on 16 December (the last remark repeated under the reply),
        """
        return [
            Event(session: session, seq: 4509, atMs: 1_000, source: "hook", kind: .turnStarted),
            Event(session: session, seq: 4510, atMs: 1_010, source: "hook",
                  kind: .userMessage(text: "Could those changes explain the duplicate?", fromPhone: false)),
            Event(session: session, seq: 4511, atMs: 2_000, source: "hook",
                  kind: .assistantMessage(id: "\(session):\(turn)", text: reply, delta: false)),
            Event(session: session, seq: 4512, atMs: 2_010, source: "hook",
                  kind: .turnEnded(reason: "end_turn", lastMessage: reply)),
        ]
    }()

    @Test(arguments: [false, true])
    func scrolledClaudePreviewBecomesTheFinalReply(reconnecting: Bool) throws {
        let events = Self.duplicateReplyTurn
        let t = SessionTimeline(sessionId: events[0].session)
        t.isLive = true
        t.apply(events.prefix(2))
        // The beginning has scrolled off when the phone sees the stream.
        t.showPreview("…we made the live text turn into")
        let liveID = try #require(t.conversationHistory.liveReply?.id)
        t.showPreview("…we made the live text turn into the finished mess")
        #expect(t.conversationHistory.liveReply?.id == liveID)
        #expect(t.preview?.hasSuffix("finished mess") == true)
        let before = t.conversationHistory.rows.map(\.id)
        #expect(before.last == liveID)
        #expect(t.textRows(working: true).map(\.id) == before)

        if reconnecting {
            t.isLive = false
            // Catch-up can overlap the events the phone already has.
            t.apply(events)
            t.isLive = true
        } else {
            t.apply([events[2]])
            #expect(t.conversationHistory.rows.map(\.id) == before)
            t.apply(events.suffix(1))
        }

        #expect(t.conversationHistory.liveReply == nil)
        #expect(t.conversationHistory.rows.map(\.id) == before)
        #expect(t.textRows(working: false).map(\.id) == before)
        #expect(t.conversationHistory.recordedIDs[liveID] == "4511")
        #expect(t.latestReply?.id == "4511")
    }

    @Test(arguments: [false, true])
    func claudeHistoryWindowHasOneReply(reconnecting: Bool) {
        let events = Self.duplicateReplyTurn
        let t = SessionTimeline(sessionId: events[0].session)
        if reconnecting {
            t.acceptWindow(Array(events.prefix(3)), from: 4509, through: 4511)
            #expect(t.conversationHistory.rows.map(\.id) == ["4510", "4511"])
            t.apply(events)
        } else {
            t.acceptWindow(events, from: 4509, through: 4512)
        }
        t.isLive = true

        #expect(t.conversationHistory.liveReply == nil)
        #expect(t.conversationHistory.rows.map(\.id) == ["4510", "4511"])
        #expect(t.textRows(working: false).map(\.id) == ["4510", "4511"])
        #expect(t.lastSeq == 4512)
    }

    @Test func differentFinalReplyKeepsTheRemarkBetweenSteps() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply(try [
            event(1, ms: 1_000, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#),
            event(2, ms: 2_000, tool),
            event(3, ms: 3_000, #"{"type":"assistant_message","message":"remark","text":"The logs show a retry.","mode":"final"}"#),
            event(4, ms: 4_000, #"{"type":"tool_call","call":"c2","tool":{"name":"Bash","kind":"execute","title":"Run tests","input":{}},"status":"completed"}"#),
        ])
        t.showPreview("…the retries never exceeded the lim")
        let liveID = try #require(t.conversationHistory.liveReply?.id)
        let reply = "The tests passed and the retries never exceeded the limit."
        t.apply(try [
            event(5, ms: 5_000, #"{"type":"assistant_message","message":"answer","text":"\#(reply)","mode":"final"}"#),
            event(6, ms: 6_000, #"{"type":"turn_ended","last_message":"\#(reply)"}"#),
        ])

        let rows = t.textRows(working: false)
        #expect(rows.map(\.id) == ["1", "2", "3", "4", liveID])
        #expect(t.conversationHistory.rows.map(\.id) == rows.map(\.id))
        #expect(t.conversationHistory.liveReply == nil)
        let replies = rows.compactMap { row -> String? in
            if case .item(.assistant(_, let text, _)) = row { return text }
            return nil
        }
        #expect(replies == ["The logs show a retry.", reply])
    }

    @Test func aReplyCanTakeOverAfterTurnEndAndGrowUnderTheSameID() throws {
        let t = SessionTimeline(sessionId: "S")
        t.showPreview("Checking the logs")
        let live = try #require(t.conversationHistory.liveReply)
        t.apply([try event(1, ms: 1_000, #"{"type":"turn_ended","reason":"completed"}"#)])
        #expect(t.conversationHistory.liveReply === live)
        t.apply([try event(2, ms: 1_100, #"{"type":"assistant_message","message":"m","text":"Checking the logs now","mode":"delta"}"#)])
        #expect(t.conversationHistory.liveReply == nil)
        #expect(t.conversationHistory.rows.map(\.id) == [live.id])
        t.apply([try event(3, ms: 1_200, #"{"type":"assistant_message","message":"m","text":" finished.","mode":"delta"}"#)])
        #expect(t.conversationHistory.rows.map(\.id) == [live.id])
        #expect(t.latestReply?.text == "Checking the logs now finished.")
    }

    @Test func anAmbiguousOpeningGivesWayToTheMessages() throws {
        let t = SessionTimeline(sessionId: "S")
        t.showPreview("Checking the logs")
        let live = try #require(t.conversationHistory.liveReply)
        t.apply(try [
            event(1, ms: 5_000, #"{"type":"assistant_message","message":"m1","text":"Checking the logs for warnings.","mode":"final"}"#),
            event(2, ms: 5_100, #"{"type":"assistant_message","message":"m2","text":"Checking the logs for errors.","mode":"final"}"#),
            event(3, ms: 5_200, #"{"type":"turn_ended","reason":"completed"}"#),
        ])
        #expect(t.conversationHistory.liveReply == nil)
        #expect(t.conversationHistory.rows.map(\.id) == ["1", "2"])
        t.apply([try event(4, ms: 6_000, #"{"type":"turn_started"}"#)])
        #expect(t.conversationHistory.liveReply == nil)
        t.showPreview("Checking the logs")
        #expect(t.preview == "Checking the logs", "a previous turn's words can be repeated")
        #expect(t.conversationHistory.liveReply?.id != live.id)
    }

    @Test func pagingKeepsThePromotedRowAtItsLivePosition() async throws {
        let t = SessionTimeline(sessionId: "S")
        let user = try event(2, ms: 2_000, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#)
        t.acceptWindow([user, try event(3, ms: 3_000, tool)], from: 2, through: 3)
        t.isLive = true
        t.showPreview("The step passed.")
        let live = try #require(t.conversationHistory.liveReply)
        let order = t.conversationHistory.rows.map(\.id)
        t.apply([try event(4, ms: 3_100, source: "transcript",
                           #"{"type":"assistant_message","message":"m","text":"The step passed.","mode":"final"}"#)])
        #expect(t.conversationHistory.rows.map(\.id) == order)
        #expect(order.suffix(2) == ["3", live.id])

        let earlier = try event(1, ms: 1_000, #"{"type":"session_started","start":"new"}"#)
        let prepended = await t.prependHistory([earlier], before: 2, next: 1)
        #expect(prepended)
        #expect(t.conversationHistory.rows.map(\.id) == ["1"] + order)
        #expect(t.latestReplyID == "4")
    }

    /// A long message from the phone comes back from Claude rewrapped as a paste:
    /// the "Handed to agent" bubble still goes away.
    @Test func aSentMessageClearsEvenIfItComesBackChanged() throws {
        let t = SessionTimeline(sessionId: "S")
        t.addPending("Not nothing.\n\nFour reasons.")
        t.addPending("next")
        t.markDelivered("Not nothing.\n\nFour reasons.")
        t.apply([try event(1, ms: 1_000, #"{"type":"user_message","text":"\n\n<pasted_content id=\"7\">\nNot nothing.\n\nFour reasons.\n</pasted_content id=\"7\">","origin":{"from":"terminal"}}"#)])
        #expect(t.pending.map(\.text) == ["next"])
        guard case .user(_, let shown, _, _, _) = t.items.last else { Issue.record("no message"); return }
        #expect(shown == "Not nothing.\n\nFour reasons.")
        // Spacing changed: still the same message.
        t.apply([try event(2, ms: 2_000, #"{"type":"user_message","text":" next\n","origin":{"from":"terminal"}}"#)])
        #expect(t.pending.isEmpty)
    }

    /// Claude's question, as Claude sends it, and the answer the phone sends back.
    @Test func aQuestionIsReadAndAnswered() throws {
        let input = try JSONDecoder().decode(JSONValue.self, from: Data(#"{"questions":[{"question":"Which next?","header":"Next","multiSelect":false,"options":[{"label":"Write-up","description":"a page"},{"label":"New test"}]},{"question":"Also?","multiSelect":true,"options":[{"label":"A"},{"label":"B"}]}]}"#.utf8))
        let qs = AgentQuestion.all(in: input)
        #expect(qs.count == 2 && qs[0].options.map(\.label) == ["Write-up", "New test"] && qs[1].multiSelect)
        let opt = try #require(AgentQuestion.option(["Which next?": "New test", "Also?": "A, B"]))
        #expect(opt.hasPrefix("answer:{"))
        #expect(AgentQuestion.answers(in: opt) == ["Which next?": "New test", "Also?": "A, B"])
        #expect(AgentQuestion.option([:]) == nil)
    }

    /// A long back-and-forth between agents reads as rounds: a pause of more than
    /// 20 minutes starts a new one, and each says how it ended.
    @Test func agentExchangesFallIntoRounds() {
        let t0 = Date(timeIntervalSince1970: 1_000_000)
        func x(_ id: String, _ min: Double, _ answer: String = "ok") -> PeerExchange {
            PeerExchange(id: id, askId: "a" + id, agent: .codex, repo: "r", question: "q", answer: answer,
                         at: t0.addingTimeInterval(min * 60))
        }
        let rounds = PeerExchange.rounds([x("1", 0), x("2", 5), x("3", 19), x("4", 60, "**SIGN OFF: yes.**\nDetails")])
        #expect(rounds.map { $0.map(\.id) } == [["1", "2", "3"], ["4"]])
        #expect(PeerExchange.gist(rounds[1]) == "SIGN OFF: yes.")
    }

    /// The Mac echoes the phone's id: the bubble goes by id, whatever the text
    /// comes back as, and a refusal lands on the right bubble.
    @Test func sentMessagesAreTrackedById() throws {
        let t = SessionTimeline(sessionId: "S")
        let a = t.addPending("same words")
        let b = t.addPending("same words")
        let wa = t.pending[0].wireId, wb = t.pending[1].wireId
        #expect(a != b)
        t.markDelivered("same words", id: wb)
        #expect(t.pending[1].delivered && !t.pending[0].delivered)
        #expect(t.markFailed(id: wa, "the session has ended"))
        #expect(t.pending[0].failed == "the session has ended")
        t.apply([try event(1, ms: 1_000, #"{"type":"user_message","text":"totally different","origin":{"from":"terminal"},"prompt_id":"\#(wb)"}"#)])
        #expect(t.pending.map(\.wireId) == [wa])
        t.dismissUnconfirmed(a)
        #expect(t.pending.isEmpty)
    }

    /// Written offline, or sent without hearing back: sent again on reconnecting,
    /// with the same id (the Mac drops a second copy); what was handed over stays.
    @Test func leftoversGoAgainWithTheirIds() {
        let t = SessionTimeline(sessionId: "S")
        let offline = t.addPending("written offline", outbox: true)
        let lost = t.addPending("sent, no answer")
        t.addPending("handed over")
        t.markUnconfirmed(lost)
        t.markDelivered("handed over")
        let ids = t.pending.prefix(2).map(\.wireId)
        let again = t.takeResendable()
        #expect(again.map(\.wireId) == ids)
        #expect(t.pending.allSatisfy { !$0.outbox && !$0.unconfirmed })
        #expect(t.takeResendable().isEmpty, "once")
        #expect(t.prepareRetry(offline)?.wireId == ids[0], "Retry keeps the id")
    }

    /// Codex's review: the same words typed on the Mac don't take a message still
    /// waiting on the phone; one cut off mid-send goes again; one kept from before the
    /// app quit comes back with its id.
    @Test func unsentMessagesStayUntilTheyGo() throws {
        let t = SessionTimeline(sessionId: "S")
        t.addPending("run the tests", outbox: true)
        t.apply([try event(1, ms: 1_000, #"{"type":"user_message","text":"run the tests","origin":{"from":"terminal"}}"#)])
        #expect(t.pending.count == 1, "typed on the Mac: not ours")
        t.apply([try event(2, ms: 2_000, #"{"type":"user_message","text":"run the tests","origin":{"from":"terminal"},"prompt_id":"someone-else"}"#)])
        #expect(t.pending.count == 1)
        let flying = t.addPending("on its way")
        t.markInFlightUnconfirmed()
        #expect(t.pending.first { $0.id == flying }?.unconfirmed == true)
        #expect(t.pending.first?.outbox == true, "the offline one stays offline")
        let id = UUID()
        t.restore(id: id, text: "kept", unconfirmed: false)
        t.restore(id: id, text: "kept", unconfirmed: false)
        #expect(t.pending.filter { $0.id == id }.count == 1)
        #expect(t.takeResendable().count == 3)
    }

    /// A PDF or image a reply names becomes a link that opens it from the Mac; web
    /// addresses and other files don't.
    @Test func mentionedFilesAreLinks() {
        #expect(FileMention.paths(in: "and `VILMAS_SKRIVBOK.pdf` (92 pages) is rebuilt") == ["VILMAS_SKRIVBOK.pdf"])
        #expect(FileMention.paths(in: "Saved figs/umap.PNG and ./out/a.jpeg, see ~/x/b.svg.") == ["figs/umap.PNG", "./out/a.jpeg", "~/x/b.svg"])
        #expect(FileMention.paths(in: "https://example.com/paper.pdf and main.rs and a.pdfx").isEmpty)
        // A backticked path with spaces is one file, not its last word.
        #expect(FileMention.paths(in: "It's in `~/Downloads/An AI-native HAGA.pdf`, and see out/a.png") == ["~/Downloads/An AI-native HAGA.pdf", "out/a.png"])
        #expect(FileMention.paths(in: "`AI-native HAGA proposal.pdf` and `report.pdf`") == ["AI-native HAGA proposal.pdf", "report.pdf"])
        let a = ReplyText.inline("Open `BOOK.pdf` or [the site](https://x.org/a.pdf)")
        let links = a.runs.compactMap(\.link)
        #expect(links.count == 2)
        #expect(FileMention.path(of: links[0]) == "BOOK.pdf")
        #expect(links[1].absoluteString == "https://x.org/a.pdf", "a link it already has stays")
    }

    /// The Files list: shown, written and mentioned files, each once, newest first,
    /// only kinds the phone opens.
    @Test func filesListsWhatTheSessionMadeAndNamed() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([
            try event(1, ms: 1_000, #"{"type":"tool_call","call":"w1","tool":{"name":"Write","kind":"edit","title":"Write report.docx","input":{},"locations":["/r/out/report.docx"]},"status":"completed"}"#),
            try event(2, ms: 1_100, #"{"type":"tool_call","call":"w2","tool":{"name":"Edit","kind":"edit","title":"Edit main.rs","input":{},"locations":["/r/src/main.rs"]},"status":"completed"}"#),
            try event(3, ms: 1_200, source: "daemon", #"{"type":"file_shared","file":"ab12-umap.png","name":"umap.png","mime":"image/png","bytes":2048}"#),
            try event(4, ms: 1_300, #"{"type":"assistant_message","message":"m1","text":"Wrote `out/report.docx` and the summary in notes.md.","mode":"final"}"#),
        ])
        let files = SessionFile.collect(t.items, cwd: "/r")
        #expect(files.map(\.name) == ["report.docx", "notes.md", "umap.png"], "in the order the reply names them")
        #expect(files[0].source == .changed, "written, then named: still written")
        #expect(files[0].place(in: "/r") == "out")
    }

    /// A figure the agent showed (`styr show`) lands in the conversation, in order.
    @Test func aShownFigureIsInTheConversation() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([
            try event(1, ms: 1_000, #"{"type":"assistant_message","message":"m1","text":"Here's the UMAP.","mode":"final"}"#),
            try event(2, ms: 1_100, source: "daemon", #"{"type":"file_shared","file":"ab12-umap.png","name":"umap.png","mime":"image/png","bytes":2048,"caption":"UMAP by state"}"#),
            try event(3, ms: 1_200, source: "daemon", #"{"type":"file_shared","file":"cd34-report.pdf","name":"report.pdf","mime":"application/pdf","bytes":9}"#),
        ])
        guard case .file(_, let f) = t.items[1], case .file(_, let pdf) = t.items[2] else {
            Issue.record("no files: \(t.items)"); return
        }
        #expect(f.isImage && f.caption == "UMAP by state" && f.file == "ab12-umap.png")
        #expect(!pdf.isImage && pdf.caption == nil)
        #expect(DaemonConnection.sharedFileCache(session: "S", file: "../x")?.lastPathComponent == "..x")
    }

    /// A screen still showing the reply before a step (and an older `styr` reading
    /// Claude's status line as text) previews only what's new.
    @Test func aPreviewShowsOnlyWhatsNew() throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([try event(1, ms: 1_000, source: "transcript",
                           #"{"type":"assistant_message","message":"m1","text":"A JSON key bug (tuple keys from `groupby`). Fixing it:","mode":"final"}"#)])
        t.showPreview("A JSON key bug (tuple keys from groupby). Fixing it:\n\nFixing JSON keys and rerunning smoke · 1m 47s")
        #expect(t.preview == nil)
        t.showPreview("A JSON key bug (tuple keys from groupby). Fixing it:\n\nAll green now.")
        #expect(t.preview == "All green now.")
    }

    /// A terminal flipping between a longer and a shorter reading (a blinking
    /// marker) mustn't make the preview, and the conversation, jump.
    @MainActor @Test func aFlipFloppingPreviewHoldsStill() async throws {
        let t = SessionTimeline(sessionId: "S")
        let long = "While they review, I'll start.\n\nWriting the helpers"
        t.showPreview(long)
        t.showPreview("Writing the helpers")
        #expect(t.preview == long, "a shorter reading waits")
        t.showPreview(long)
        try await Task.sleep(for: .milliseconds(1_200))
        #expect(t.preview == long, "it came back: the shorter one never showed")
        // A blink (nothing, then the text again) keeps it.
        t.showPreview(nil)
        t.showPreview(long)
        try await Task.sleep(for: .milliseconds(1_600))
        #expect(t.preview == long)
    }

    /// Stopping from the phone records no reply: the streamed text is the only copy.
    @Test(arguments: [false, true])
    func anInterruptedPreviewStaysUntilItsRecordArrives(nextPrompt: Bool) throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([try event(1, ms: 1_000, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#)])
        t.showPreview("The first half of the answer")
        let live = try #require(t.conversationHistory.liveReply)
        t.apply([try event(2, ms: 2_000, #"{"type":"turn_ended","reason":"interrupted"}"#)])
        t.showPreview(nil)
        if nextPrompt {
            t.apply([try event(3, ms: 3_000, #"{"type":"user_message","text":"again","origin":{"from":"terminal"}}"#)])
        }
        let after = nextPrompt ? ["3"] : []
        #expect(t.textRows(working: false).map(\.id) == ["1", live.id] + after)
        guard case .assistant(_, let kept, _) = t.items[1] else { Issue.record("text vanished"); return }
        #expect(kept == "The first half of the answer\n\n*Interrupted*")
        #expect(t.latestReply == nil, "only recorded replies trigger speech")

        let reply = "The first half of the answer, and the rest."
        t.apply([try event(4, ms: 4_000, source: "transcript",
                           #"{"type":"assistant_message","message":"m","text":"\#(reply)","mode":"final"}"#)])
        #expect(t.conversationHistory.rows.map(\.id) == ["1", live.id] + after)
        #expect(t.latestReply?.text == reply)
    }

    @Test func aCompletedTurnWithoutARecordKeepsItsTextPastTheNextPrompt() throws {
        let t = SessionTimeline(sessionId: "S")
        t.showPreview("Only on the screen")
        let live = try #require(t.conversationHistory.liveReply)
        t.apply(try [
            event(1, ms: 1_000, #"{"type":"turn_ended","reason":"end_turn","last_message":"Only on the screen"}"#),
            event(2, ms: 2_000, #"{"type":"user_message","text":"next","origin":{"from":"terminal"}}"#),
        ])
        #expect(t.conversationHistory.rows.map(\.id) == [live.id, "2"])
    }

    /// An older wrapper sends its notice again, after the reply is recorded and
    /// while the turn still runs.
    @Test(arguments: ["\n\n", "\n", " "])
    func aNoticePreviewAfterTheRecordStaysAway(separator: String) throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([try event(1, ms: 1_000, #"{"type":"assistant_message","message":"m","text":"All tests pass.","mode":"final"}"#)])
        t.showPreview("All tests pass.\(separator)✔ Update installed · /restart to apply")
        #expect(t.preview == nil)
        t.showPreview("✔ Update installed · /restart to apply")
        #expect(t.preview == nil)
        t.showPreview("Update installed")
        #expect(t.preview == "Update installed", "a reply's own words stay")
    }

    /// Text the Mac withdraws goes, even while status updates repeat the empty preview.
    @Test func aWithdrawnPreviewIsDropped() async throws {
        let t = SessionTimeline(sessionId: "S")
        t.showPreview("Checking the logs")
        #expect(t.conversationHistory.liveReply != nil)
        t.showPreview(nil)
        for _ in 0..<30 where t.preview != nil {
            t.showPreview(nil)
            try await Task.sleep(for: .milliseconds(100))
        }
        #expect(t.preview == nil)
        #expect(t.conversationHistory.liveReply == nil)
        #expect(t.conversationHistory.rows.isEmpty)
    }

    /// An older wrapper's preview carries Claude's updater notice, which is left
    /// out, so the text turns into the reply in place.
    @Test(arguments: ["\n", " "])
    func aPreviewWithAnUpdateNoticeBecomesTheReply(separator: String) throws {
        let t = SessionTimeline(sessionId: "S")
        t.apply([try event(1, ms: 1_000, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#)])
        t.showPreview("All tests pass.\(separator)✔ Update installed · /restart to apply")
        #expect(t.preview == "All tests pass.")
        let liveID = try #require(t.conversationHistory.liveReply?.id)
        t.apply([try event(2, ms: 2_000, #"{"type":"assistant_message","message":"m","text":"All tests pass.","mode":"final"}"#)])
        #expect(t.preview == nil)
        #expect(t.conversationHistory.liveReply == nil)
        #expect(t.textRows(working: true).map(\.id) == ["1", liveID])
        t.apply([try event(3, ms: 2_100, #"{"type":"turn_ended","reason":"completed"}"#)])
        #expect(t.conversationHistory.rows.map(\.id) == ["1", liveID])
    }

    /// Live, a step that starts while its text still shows as the preview doesn't
    /// blank it: the text turns into the message in place, the step shows after.
    @Test func theTextBeforeAStepStaysUntilItArrives() async throws {
        let t = SessionTimeline(sessionId: "S")
        t.isLive = true
        t.showPreview("I'll read the notes first.")
        t.apply([try event(1, ms: 2_000, tool)])
        #expect(t.preview == "I'll read the notes first.")
        let liveID = try #require(t.conversationHistory.liveReply?.id)
        #expect(!t.conversationHistory.rows.contains { $0.id == "1" }, "the step waits")
        t.apply([try event(2, ms: 1_900, source: "transcript",
                           #"{"type":"assistant_message","message":"m1","text":"I'll read the notes first.","mode":"final"}"#)])
        #expect(t.preview == nil)
        #expect(t.conversationHistory.rows.last?.id == liveID)
        for _ in 0..<30 where t.conversationHistory.rows.last?.id != "1" {
            try await Task.sleep(for: .milliseconds(100))
        }
        #expect(t.conversationHistory.rows.map(\.id).suffix(2) == [liveID, "1"])
    }

    @Test func anUnmatchedPreviewSurvivesToolReleaseAndALateRemarkGoesAfterTheTool() async throws {
        let t = SessionTimeline(sessionId: "S")
        t.isLive = true
        t.showPreview("Checking the original input.")
        let live = try #require(t.conversationHistory.liveReply)
        t.apply([try event(1, ms: 2_000, tool)])
        for _ in 0..<30 where !t.conversationHistory.rows.contains(where: { $0.id == "1" }) {
            try await Task.sleep(for: .milliseconds(100))
        }
        let visible = t.conversationHistory.rows.map(\.id)
        #expect(visible.suffix(2) == [live.id, "1"])
        t.apply([try event(2, ms: 2_100, source: "transcript",
                           #"{"type":"assistant_message","message":"m","text":"Checking the output instead.","mode":"final"}"#)])
        t.showStatus(nil)
        t.showPreview(nil)
        #expect(t.conversationHistory.rows.map(\.id) == visible + ["2"])
        #expect(t.conversationHistory.liveReply === live)
        #expect(t.preview == "Checking the original input.")

        t.showPreview("Now running the verification against the fixture.")
        #expect(t.preview == "Now running the verification against the fixture.")
        #expect(t.conversationHistory.liveReply?.id != live.id)
    }

    /// A command left running in the background counts until Claude says it's done;
    /// a compaction doesn't end it, a new Claude process does.
    @Test func backgroundTasksRunUntilTheyEnd() throws {
        let now = Int64(SessionTimeline.tasksRecordedSince.timeIntervalSince1970 * 1000) + 60_000
        let bg = #"{"type":"tool_call","call":"b1","tool":{"name":"Bash","kind":"execute","title":"Run `make`","input":{"command":"make","description":"Build it","run_in_background":true}},"status":"completed"}"#
        let agent = #"{"type":"tool_call","call":"a1","tool":{"name":"Agent","kind":"other","title":"Agent","input":{"description":"Review the parser","run_in_background":true}},"status":"completed"}"#
        let t = SessionTimeline(sessionId: "S")
        let at = Date(timeIntervalSince1970: Double(now) / 1000 + 5)
        t.apply([try event(1, ms: now, bg), try event(2, ms: now + 1, agent), try event(3, ms: now + 2, tool)])
        #expect(t.running(at: at).map(\.title) == ["Build it", "Review the parser"])
        #expect(t.running(at: at).map(\.isAgent) == [false, true])
        t.apply([try event(4, ms: now + 3, #"{"type":"session_started","start":"compact"}"#),
                 try event(5, ms: now + 4, #"{"type":"task_ended","call":"b1","status":"completed","summary":"Background command \"Build it\" completed (exit code 0)"}"#)])
        #expect(t.running(at: at).map(\.id) == ["a1"])
        #expect(t.tasks.first?.ended?.summary == "Background command \"Build it\" completed (exit code 0)")
        t.apply([try event(6, ms: now + 5, #"{"type":"session_ended"}"#)])
        #expect(t.running(at: at).isEmpty)
        // From before endings were recorded: not listed.
        let old = SessionTimeline(sessionId: "S")
        old.apply([try event(1, ms: 2_000, bg)])
        #expect(old.tasks.isEmpty)
    }

    /// A task with no end on record counts as running for 12 hours, then as ended
    /// ("no end seen"): it's not counted or listed as running, but is still in `tasks`.
    @Test func tasksWithoutAnEndGoStaleAfterTwelveHours() throws {
        let now = Int64(SessionTimeline.tasksRecordedSince.timeIntervalSince1970 * 1000) + 60_000
        let bg = #"{"type":"tool_call","call":"b1","tool":{"name":"Bash","kind":"execute","title":"Run `wait`","input":{"command":"wait","description":"Wait for the helper","run_in_background":true}},"status":"completed"}"#
        let t = SessionTimeline(sessionId: "S")
        t.apply([try event(1, ms: now, bg)])
        let start = Date(timeIntervalSince1970: Double(now) / 1000)
        #expect(t.running(at: start.addingTimeInterval(11 * 3600)).map(\.id) == ["b1"])
        #expect(t.running(at: start.addingTimeInterval(13 * 3600)).isEmpty)
        #expect(t.tasks.map(\.id) == ["b1"])
        #expect(t.tasks[0].isStale(at: start.addingTimeInterval(13 * 3600)))
        #expect(!t.tasks[0].isStale(at: start.addingTimeInterval(11 * 3600)))
        // A task that did end is never stale, however long ago it started.
        t.apply([try event(2, ms: now + 1, #"{"type":"task_ended","call":"b1","status":"completed","summary":null}"#)])
        #expect(!t.tasks[0].isStale(at: start.addingTimeInterval(30 * 3600)))
        #expect(t.running(at: start.addingTimeInterval(30 * 3600)).isEmpty)
    }
}

