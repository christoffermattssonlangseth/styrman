import Foundation
import Observation
import SwiftUI
import Testing
import UIKit
@testable import Styrman

/// What a working agent's events redraw: a long session's conversation at most 4
/// times a second, the open approvals and the latest reply only when they change,
/// and the message box not at all (typing must never wait on the conversation).
@Suite @MainActor struct ConversationRedrawTests {
    private func event(_ seq: UInt64, _ kind: String) throws -> Event {
        let json = #"{"session":"S","seq":\#(seq),"at_ms":\#(1_000 + seq),"source":"hook","kind":\#(kind)}"#
        return try JSONDecoder().decode(Event.self, from: Data(json.utf8))
    }

    private func toolCall(_ seq: UInt64) throws -> Event {
        try event(seq, #"{"type":"tool_call","call":"c\#(seq)","tool":{"name":"Read","kind":"read","title":"Read file \#(seq)","input":{}},"status":"completed"}"#)
    }

    private func timeline(tools: Int) throws -> SessionTimeline {
        let t = SessionTimeline(sessionId: "S")
        let steps = try (0..<tools).map { try toolCall(UInt64($0) + 2) }
        t.apply([try event(1, #"{"type":"user_message","text":"go","origin":{"from":"terminal"}}"#)] + steps)
        return t
    }

    /// Whether reading `read` registers a dependency that `change` fires.
    private func fires(_ read: @escaping () -> Void, when change: () throws -> Void) rethrows -> Box {
        let box = Box()
        withObservationTracking(read) { box.fired = true }
        try change()
        return box
    }

    final class Box: @unchecked Sendable { var fired = false }

    @Test func bigSessionConversationRedrawsAtMostFourTimesASecond() async throws {
        let t = try timeline(tools: SessionTimeline.throttledAbove + 10)
        let before = t.conversationHistory.items.count
        try await Task.sleep(for: .milliseconds(50)) // the refresh for loading it
        let box = try fires({ _ = t.conversationHistory }, when: {
            t.apply([try toolCall(UInt64(SessionTimeline.throttledAbove + 20))])
        })
        #expect(!box.fired, "an event redrew the whole conversation at once")
        for _ in 0..<20 where !box.fired { try await Task.sleep(for: .milliseconds(50)) }
        #expect(box.fired, "the new step never showed")
        for _ in 0..<20 where t.conversationHistory.items.count == before { try await Task.sleep(for: .milliseconds(50)) }
        #expect(t.conversationHistory.items.count == before + 1)
    }

    @Test func smallSessionConversationRedrawsAtOnce() throws {
        let t = try timeline(tools: 3)
        _ = t.conversationHistory
        let box = try fires({ _ = t.conversationHistory }, when: { t.apply([try toolCall(50)]) })
        #expect(box.fired)
        #expect(t.conversationHistory.items.count == 5)
    }

    @Test func prependPublishesRebuiltHistoryBeforeNotifyingObservers() async throws {
        let t = SessionTimeline(sessionId: "S")
        t.acceptWindow([try toolCall(3)], from: 3, through: 3)
        #expect(t.conversationHistory.items.map(\.id) == ["3"])
        let page = [
            try event(1, #"{"type":"user_message","text":"First","origin":{"from":"terminal"}}"#),
            try event(2, #"{"type":"user_message","text":"Second","origin":{"from":"terminal"}}"#),
        ]
        let observed = Box()
        withObservationTracking {
            _ = t.activeFollowUpTurn
        } onChange: {
            MainActor.assumeIsolated {
                observed.fired = true
                #expect(t.conversationHistory.items.map(\.id) == ["1", "2", "3"])
            }
        }

        let prepended = await t.prependHistory(page, before: 3, next: 1)
        #expect(prepended)
        #expect(observed.fired)
        #expect(t.conversationHistory.items.map(\.id) == ["1", "2", "3"])
    }

    @Test func pendingPromptEchoPublishesTogetherWithHistory() throws {
        let t = try timeline(tools: 0)
        let id = t.addPending("Continue")
        let other = t.addPending("Keep queued")
        #expect(t.conversationHistory.items.map(\.id) == ["1"])

        let observed = Box()
        withObservationTracking {
            _ = t.pending
        } onChange: {
            MainActor.assumeIsolated {
                observed.fired = true
                #expect(t.pending.map(\.id) == [other])
                #expect(t.conversationHistory.items.map(\.id) == ["1", "2"])
            }
        }
        t.apply([try event(2, #"{"type":"user_message","text":"Continue","origin":{"from":"remote"},"prompt_id":"\#(id.uuidString)"}"#)])

        #expect(observed.fired)
        #expect(t.pending.map(\.id) == [other])
        #expect(t.conversationHistory.items.map(\.id) == ["1", "2"])
    }

    @Test func openApprovalsRedrawOnlyWhenOneComesOrGoes() throws {
        let t = try timeline(tools: 3)
        let quiet = try fires({ _ = t.openPermissions }, when: { t.apply([try toolCall(50)]) })
        #expect(!quiet.fired, "a tool call redrew the waiting bar")
        let asked = try fires({ _ = t.openPermissions }, when: {
            t.apply([try event(51, #"{"type":"permission_requested","request":"r1","call":null,"tool":{"name":"Bash","kind":"execute","title":"Run `ls`","input":{}},"reason":null,"options":[],"expires_at_ms":null}"#)])
        })
        #expect(asked.fired)
        #expect(t.openPermissions.count == 1)
        let answered = try fires({ _ = t.openPermissions }, when: {
            t.apply([try event(52, #"{"type":"permission_resolved","request":"r1","outcome":{"outcome":"cancelled"},"by":{"by":"terminal"}}"#)])
        })
        #expect(answered.fired)
        #expect(t.openPermissions.isEmpty)
    }

    @Test func latestReplyRedrawsOnlyForReplies() throws {
        let t = try timeline(tools: 3)
        let quiet = try fires({ _ = t.latestReply }, when: { t.apply([try toolCall(50)]) })
        #expect(!quiet.fired)
        let replied = try fires({ _ = t.latestReply }, when: {
            t.apply([try event(51, #"{"type":"assistant_message","message":"m","text":"Done.","mode":"final"}"#)])
        })
        #expect(replied.fired)
        #expect(t.latestReply?.text == "Done.")
    }

    @Test func exchangeAnswersFollowThrottledReplyChanges() async throws {
        let t = try timeline(tools: SessionTimeline.throttledAbove + 10)
        let head = "Checking the retry limit"
        let clipped: Set<String> = [head + "…"]
        let seq = t.lastSeq + 1
        let initial = try fires({ _ = t.fullExchangeAnswers(for: clipped) }, when: {
            t.apply([try event(seq, #"{"type":"assistant_message","message":"m","text":"\#(head)","mode":"delta"}"#)])
        })
        for _ in 0..<20 where !initial.fired { try await Task.sleep(for: .milliseconds(50)) }
        #expect(initial.fired)
        #expect(t.fullExchangeAnswers(for: clipped).isEmpty)

        let complete = fires({ _ = t.fullExchangeAnswers(for: []) }, when: {})
        let changed = try fires({ _ = t.fullExchangeAnswers(for: clipped) }, when: {
            t.apply([try toolCall(seq + 1)])
        })
        #expect(!changed.fired)
        t.apply([try event(seq + 2, #"{"type":"assistant_message","message":"m","text":" is complete.","mode":"delta"}"#)])
        #expect(!changed.fired, "a large helper's reply update must use the throttled refresh")
        #expect(t.fullExchangeAnswers(for: clipped).isEmpty)
        for _ in 0..<20 where !changed.fired { try await Task.sleep(for: .milliseconds(50)) }
        #expect(changed.fired)
        #expect(!complete.fired)
        #expect(t.fullExchangeAnswers(for: clipped) == [head + "…": head + " is complete."])

        let history = fires({ _ = t.hasContent }, when: {})
        let toolsOnly = try fires({ _ = t.fullExchangeAnswers(for: clipped) }, when: {
            t.apply([try toolCall(seq + 3)])
        })
        for _ in 0..<20 where !history.fired { try await Task.sleep(for: .milliseconds(50)) }
        #expect(history.fired)
        #expect(!toolsOnly.fired)

        t.resetHistory()
        #expect(t.fullExchangeAnswers(for: clipped).isEmpty)
    }

    @Test func growingReplyDoesNotInvalidateItsIdentity() throws {
        let t = try timeline(tools: 3)
        let arrived = try fires({ _ = t.latestReplyID }, when: {
            t.apply([try event(50, #"{"type":"assistant_message","message":"m","text":"Still","mode":"delta"}"#)])
        })
        #expect(arrived.fired)
        #expect(t.latestReplyID == "50")

        let grew = try fires({ _ = t.latestReplyID }, when: {
            t.apply([try event(51, #"{"type":"assistant_message","message":"m","text":" working.","mode":"delta"}"#)])
        })
        #expect(!grew.fired)
        #expect(t.latestReply?.text == "Still working.")
        let reset = fires({ _ = t.latestReplyID }, when: { t.resetHistory() })
        #expect(reset.fired)
        #expect(t.latestReplyID == nil)
    }

    @Test func previewGrowthOnlyInvalidatesTheLiveReply() throws {
        let t = try timeline(tools: SessionTimeline.throttledAbove + 10)
        t.showPreview("Checking")
        let live = try #require(t.conversationHistory.liveReply)
        let history = fires({ _ = t.conversationHistory }, when: { t.showPreview("Checking the retry limit") })
        let reply = fires({ _ = live.text }, when: { t.showPreview("Checking the retry limit again") })
        #expect(!history.fired)
        #expect(reply.fired)
    }

    @Test func aThrottledHandoffKeepsTheLiveRowUntilTheRecordedRowCanDraw() async throws {
        let t = try timeline(tools: SessionTimeline.throttledAbove + 10)
        t.showPreview("Checking the retry limit")
        let before = t.conversationHistory
        let live = try #require(before.liveReply)
        let rowIDs = before.rows.map(\.id)
        let textIDs = t.textRows(working: true).map(\.id)
        let seq = t.lastSeq + 1
        let body = "Checking the retry limit is complete."
        t.apply([try event(seq, #"{"type":"assistant_message","message":"m","text":"\#(body)","mode":"final"}"#)])

        let cached = t.conversationHistory
        #expect(cached.liveReply === live)
        #expect(cached.rows.map(\.id) == rowIDs)
        #expect(live.text == "Checking the retry limit")

        for _ in 0..<20 where t.conversationHistory.liveReply != nil {
            try await Task.sleep(for: .milliseconds(50))
        }
        let after = t.conversationHistory
        #expect(after.liveReply == nil)
        #expect(after.rows.map(\.id) == rowIDs)
        #expect(t.textRows(working: true).map(\.id) == textIDs)
        guard case .assistant(let id, let text, _)? = after.items.last else {
            Issue.record("Expected the recorded reply in the live slot")
            return
        }
        #expect(id == live.id && text == body)
    }

    @Test func theWorkingFooterDoesNotDependOnPreviewOrPendingPrompts() throws {
        let t = try timeline(tools: 1)
        let footer = ConversationWorkingFooter(timeline: t, agent: .claude, cwd: nil, working: true)
        let preview = fires({ _ = footer.body }, when: { t.showPreview("Checking") })
        let pending = fires({ _ = footer.body }, when: { _ = t.addPending("Next prompt") })
        #expect(!preview.fired)
        #expect(!pending.fired)
        #expect(footer.working)
    }

    @Test func heldToolChangesDoNotInvalidateLongHistoryBeforeReveal() async throws {
        let t = try timeline(tools: SessionTimeline.throttledAbove + 10)
        t.isLive = true
        let count = t.conversationHistory.items.count
        let recordedCount = t.items.count
        try await Task.sleep(for: .milliseconds(50))
        let seq = UInt64(SessionTimeline.throttledAbove + 20)
        let redraw = try fires({ _ = t.conversationHistory }, when: {
            t.apply([
                try toolCall(seq),
                try event(seq + 1, #"{"type":"tool_call","call":"c\#(seq)","tool":{"name":"Read","kind":"read","title":"Updated","input":{}},"status":"completed"}"#),
            ])
        })
        #expect(t.items.count == recordedCount + 1)
        try await Task.sleep(for: .milliseconds(350))
        #expect(!redraw.fired)
        #expect(t.conversationHistory.items.count == count)
        for _ in 0..<40 where !redraw.fired { try await Task.sleep(for: .milliseconds(50)) }
        #expect(redraw.fired)
        let shown = t.conversationHistory.items.last
        if case .tool(_, let tool) = shown {
            #expect(tool.tool.title == "Updated")
        } else {
            Issue.record("The held tool was not revealed")
        }
    }

    @Test func composerControlsObserveContentChangesWithoutWatchingEachCharacter() {
        let input = ComposerInput()
        let started = fires({ _ = input.content }, when: { input.text = "\n " })
        #expect(started.fired)
        #expect(input.content == .whitespace)
        let sendable = fires({ _ = input.content }, when: { input.text = "hello" })
        #expect(sendable.fired)
        #expect(input.content == .text)

        let field = fires({ _ = input.text }, when: { input.text += " there" })
        let controls = fires({ _ = input.content }, when: { input.text += "!" })
        #expect(field.fired)
        #expect(!controls.fired)
        let cleared = fires({ _ = input.content }, when: { input.text = "" })
        #expect(cleared.fired)
        #expect(input.content == .empty)
    }

    @Test func messageFieldSizeTracksWrapsTrailingLinesFontAndLimits() {
        var sizing = MessageFieldSizing()
        let font = UIFont.systemFont(ofSize: 17)
        let single = sizing.size(text: "Hello", width: 200, font: font, lines: 1...8)
        let sameLine = sizing.size(text: "Hello there", width: 200, font: font, lines: 1...8)
        #expect(single == sameLine)
        #expect(sizing.size(text: "Hello there", width: 34, font: font, lines: 1...8).height > single.height)
        #expect(sizing.size(text: "Hello there", width: 200, font: font, lines: 1...8) == single)
        #expect(sizing.size(text: "Hello there\n", width: 200, font: font, lines: 1...8).height > single.height)
        #expect(sizing.size(text: "Hello there\n", width: 200, font: font, lines: 1...1) == single)
        #expect(sizing.size(text: "Hello", width: 200, font: .systemFont(ofSize: 30), lines: 1...8).height > single.height)
    }

    /// Scrolled up, `shown` grows by the rows added so the top row stays put. The
    /// count must be Text First's own rows (a remark stays, a run of steps is one
    /// line), not the history's: counting those drew rows in above what you were
    /// reading (a jump).
    @Test func textFirstRowCountFollowsItsOwnRowsWhileWorking() throws {
        let t = try timeline(tools: 2)
        let rows = ConversationRows.rowCount(t, textFirst: true, status: .working)
        let historyRows = t.conversationHistory.rows.count
        t.apply([
            try event(50, #"{"type":"assistant_message","message":"m","text":"Looking further.","mode":"final"}"#),
            try toolCall(51),
        ])
        #expect(t.conversationHistory.rows.count == historyRows + 2)
        #expect(ConversationRows.rowCount(t, textFirst: true, status: .working) == rows + 2)
        #expect(ConversationRows.rowCount(t, textFirst: true, status: .working) == t.textRows(working: true).count)
        #expect(ConversationRows.rowCount(t, textFirst: false, status: .working) == historyRows + 2)
    }

    @Test func visibleWorkRowUsesThePromptOutsideTheVisiblePage() throws {
        let t = try timeline(tools: 2)
        let rows = t.textRows(working: true)
        let firstVisible = rows.suffix(1).startIndex
        #expect(firstVisible > rows.startIndex)
        #expect(TextRow.turnSeq(at: firstVisible, in: rows) == 1)
        #expect(TextRow.turnSeq(at: rows.startIndex, in: rows) == nil)
    }

    @Test func messageBoxIgnoresRedrawsThatChangeNothingItShows() {
        func box(status: SessionStatus = .working, targets: [String] = ["a", "b"], prefill: String? = nil,
                 next: @escaping () -> Void = {}) -> Composer {
            Composer(sessionId: "S", status: status, agent: "Claude", folder: "/r", walk: nil,
                     voiceControls: { fatalError("not called") }, canStop: true, model: "Opus",
                     prefill: .constant(prefill), nextAgent: next, agentTargets: targets)
        }
        // A new closure each redraw is not a change.
        #expect(box(next: {}) == box(next: { print("other") }))
        #expect(box() != box(status: .waiting))
        #expect(box() != box(targets: ["a", "c"]))
        #expect(box() != box(prefill: "Ask Codex: "))
    }

    @Test func queuedBubbleShowsWhyItWaitsAndConfirmsTypingIntoAMenu() {
        var prompt = SessionTimeline.PendingPrompt(text: "Keep going")
        #expect(prompt.waitingReason(menuOpen: false) == nil)
        #expect(prompt.typeNowAction(allowed: true, menuOpen: false) == nil)

        prompt.queued = true
        #expect(prompt.waitingReason(menuOpen: false) == "Waiting for the agent to finish")
        #expect(prompt.waitingReason(menuOpen: true) == "Waiting: a menu is open in the terminal")
        #expect(prompt.waitingReason(menuOpen: false, questionOpen: true) == "Waiting for an answer to the question")
        #expect(prompt.typeNowAction(allowed: false, menuOpen: true) == nil)
        #expect(prompt.typeNowAction(allowed: true, menuOpen: false) == .send)
        #expect(prompt.typeNowAction(allowed: true, menuOpen: true) == .confirmMenu)

        prompt.recalling = true
        #expect(prompt.typeNowAction(allowed: true, menuOpen: true) == nil)
        prompt.recalling = false
        prompt.delivered = true
        #expect(prompt.waitingReason(menuOpen: true) == nil)
        #expect(prompt.typeNowAction(allowed: true, menuOpen: true) == nil)
    }

    @Test func conversationRowsIgnoreRedrawsThatChangeNothingTheyShow() {
        let t = SessionTimeline(sessionId: "S")
        func rows(status: SessionStatus = .working, shown: Int = 60) -> ConversationRows {
            ConversationRows(timeline: t, sessionId: "S", agent: .claude, status: status, cwd: "/r",
                             latestReplyId: nil, textFirst: true, terminalLook: false, shown: shown) { _ in }
        }
        #expect(rows() == rows())
        #expect(rows() != rows(status: .waiting))
        #expect(rows() != rows(shown: 72))
        #expect(rows() != ConversationRows(timeline: SessionTimeline(sessionId: "S"), sessionId: "S", agent: .claude,
                                           status: .working, cwd: "/r", latestReplyId: nil, textFirst: true,
                                           terminalLook: false, shown: 60) { _ in })
    }

    @Test func touchAtTheEndKeepsFollowingWhenOnlyContentGrows() {
        let pin = GesturePin()
        pin.begin(atBottom: true, offset: 500)
        pin.moved(offset: 500)           // a tool card arrives: height grows, offset stays
        #expect(pin.holdsBottom)
        pin.moved(offset: 498)           // a couple of points of finger drift
        #expect(pin.holdsBottom)
        let repin = pin.end()
        #expect(repin)
    }

    @Test func draggingUpOrStartingAwayFromTheEndDoesNotRepin() {
        let up = GesturePin()
        up.begin(atBottom: true, offset: 500)
        up.moved(offset: 400)
        #expect(!up.holdsBottom)
        let upEnd = up.end()
        #expect(!upEnd)
        let away = GesturePin()
        away.begin(atBottom: false, offset: 100)
        let awayEnd = away.end()
        #expect(!awayEnd)
    }
}
