// A typed message answers a single open question card as its free-text answer
// (the app decides; the Mac never guesses), and a reconnect restores open cards.

import Foundation
import Testing
@testable import Styrman

@Suite struct QuestionFreeTextTests {
    private func card(_ request: String, questions: Int = 1, open: Bool = true) -> PermissionItem {
        let q: JSONValue = .object([
            "question": .string("Om bara sidan 23 (\"Hitta alla A\") tas bort?"),
            "multiSelect": .bool(false),
            "options": .array([.object(["label": .string("Flytta labyrinten")])]),
        ])
        var item = PermissionItem(
            request: request,
            tool: ToolInfo(name: "AskUserQuestion", kind: .other, title: "Asks",
                           input: .object(["questions": .array(Array(repeating: q, count: questions))]), locations: nil),
            reason: nil,
            options: [PermissionOption(id: "answer", kind: .other, label: "Answer")])
        if !open { item.resolution = (.cancelled, .daemon) }
        return item
    }

    @Test func oneOpenSingleQuestionTakesTheMessage() {
        #expect(AgentQuestion.freeTextTarget(in: [card("r1")])?.request == "r1")
    }

    @Test func severalQuestionsOrCardsOrNoneLeaveTheMessageQueued() {
        #expect(AgentQuestion.freeTextTarget(in: [card("r1", questions: 2)]) == nil)
        #expect(AgentQuestion.freeTextTarget(in: [card("r1"), card("r2")]) == nil)
        #expect(AgentQuestion.freeTextTarget(in: [card("r1", open: false)]) == nil)
        #expect(AgentQuestion.freeTextTarget(in: []) == nil)
    }

    @Test func theMessageIsTheCardsFreeTextAnswer() throws {
        let option = try #require(AgentQuestion.freeTextOption(card("r1"), text: "  Byt mot ett pussel \n"))
        let given = try #require(AgentQuestion.answers(in: option))
        #expect(given["Om bara sidan 23 (\"Hitta alla A\") tas bort?"] == "Byt mot ett pussel")
        #expect(AgentQuestion.freeTextOption(card("r1"), text: "  \n") == nil)
    }

    @Test func aQueuedMessageBehindAQuestionSaysSo() {
        var p = SessionTimeline.PendingPrompt(text: "hej")
        p.queued = true
        #expect(p.waitingReason(menuOpen: false, questionOpen: true) == "Waiting for an answer to the question")
    }

    @Test func subscribedCarriesTheOpenCards() throws {
        let frame = #"{"type":"subscribed","session":"S","last_seq":9,"pending_requests":[{"session":"S","request":"R1","seq":7}]}"#
        guard case .subscribed(let session, let last, let pending) = try JSONDecoder().decode(ServerMsg.self, from: Data(frame.utf8)) else {
            Issue.record("not subscribed"); return
        }
        #expect(session == "S" && last == 9)
        #expect(pending == [PendingCard(session: "S", request: "R1", seq: 7)])
        // An older Mac sends none.
        guard case .subscribed(_, _, let none) = try JSONDecoder().decode(
            ServerMsg.self, from: Data(#"{"type":"subscribed","session":"S","last_seq":9}"#.utf8)) else {
            Issue.record("not subscribed"); return
        }
        #expect(none.isEmpty)
    }
}
