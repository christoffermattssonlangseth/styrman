import Foundation
import Observation
import SwiftUI
import Testing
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

    /// Scrolled up, `shown` grows by the rows added so the top row stays put. Text
    /// first folds a working turn's remarks and steps into one line: counting the
    /// history's rows instead drew rows in above what you were reading (a jump).
    @Test func textFirstRowCountIgnoresStepsAndRemarksWhileWorking() throws {
        let t = try timeline(tools: 2)
        let rows = ConversationRows.rowCount(t, textFirst: true, status: .working)
        let historyRows = t.conversationHistory.rows.count
        t.apply([
            try event(50, #"{"type":"assistant_message","message":"m","text":"Looking further.","mode":"final"}"#),
            try toolCall(51),
        ])
        #expect(t.conversationHistory.rows.count == historyRows + 2)
        #expect(ConversationRows.rowCount(t, textFirst: true, status: .working) == rows)
        #expect(ConversationRows.rowCount(t, textFirst: false, status: .working) == historyRows + 2)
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
