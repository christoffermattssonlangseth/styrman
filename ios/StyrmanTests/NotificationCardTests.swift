import Foundation
import Testing
import UserNotifications
@testable import Styrman

@Suite struct NotificationCardTests {
    private func card(_ category: String, info: [AnyHashable: Any] = [:]) -> NotificationCard {
        NotificationCard(category: category, title: "Claude · styrman", body: "Short preview",
                         info: info, date: Date(timeIntervalSince1970: 123))
    }

    @Test func finishedTurnUsesHistoricalReferenceAndNativeReply() throws {
        var card = card("TURN", info: ["session": "sid", "request": "turn-42"])
        #expect(card.kind == .turn)
        #expect(card.repo == "styrman")
        #expect(card.agent == "Claude")
        #expect(card.turn == 42)
        #expect(card.request == nil)
        #expect(card.incomplete)
        let brief = try JSONDecoder().decode(QuickAnswer.Brief.self, from: Data("""
        {"repo":"repo", "agent":"Codex", "status":"waiting", "accepts_prompts":true,
         "answer":"Full **answer**", "next_steps":["Run tests", "Show changes"], "next_steps_turn":42}
        """.utf8))
        card.apply(brief)
        #expect(card.text == "Full **answer**")
        #expect(!card.incomplete)
        #expect(card.actions().map(\.id) == ["REPLY", "STEP_0", "STEP_1"])
        #expect(card.actions()[0].systemAction is UNTextInputNotificationAction)
        #expect(card.actions()[1].title == "Run tests")
    }

    @Test func permissionOptionsFollowTheOpenCard() throws {
        var card = card("PERMISSION", info: ["request": "p"])
        let body = """
        {"open":true, "agent":"Claude", "repo":"repo", "text":"git status", "options":[
           {"id":"once", "kind":"allow_once", "label":"Allow"},
           {"id":"always", "kind":"allow_always", "label":"Always"},
           {"id":"no", "kind":"reject_once", "label":"No"}
        ]}
        """
        card.apply(try JSONDecoder().decode(QuickAnswer.Details.self, from: Data(body.utf8)))
        #expect(card.kind == .approval)
        #expect(card.text == "git status")
        #expect(card.allow == "once")
        #expect(card.actions().map(\.id) == ["ALLOW", "DENY", "ALWAYS", "DENY_REASON"])
        #expect(card.actions().last?.systemAction is UNTextInputNotificationAction)
        let closed = body.replacingOccurrences(of: "true", with: "false")
        card.apply(try JSONDecoder().decode(QuickAnswer.Details.self, from: Data(closed.utf8)))
        #expect(card.actions() == [NotificationCard.open])
    }

    @Test func questionOptionsUseTheExistingStructuredAnswer() throws {
        var card = card("QUESTION", info: ["request": "q"])
        let details = try JSONDecoder().decode(QuickAnswer.Details.self, from: Data("""
        {"open":true, "agent":"Claude", "repo":"repo", "text":"Question", "options":[],
         "questions":[{"question":"Which?", "multiSelect":false, "options":[{"label":"A"},{"label":"B"}]}]}
        """.utf8))
        card.apply(details)
        #expect(card.kind == .question)
        #expect(card.actions().map(\.id) == ["QUESTION_TEXT", "QUESTION_0", "QUESTION_1"])
        #expect(NotificationCard.answerOption(["Which?": "B"]) == #"answer:{"Which?":"B"}"#)
        #expect(card.actions().first?.systemAction is UNTextInputNotificationAction)
    }

    @Test func actionResultsDistinguishFailureFromPartialSuccess() {
        #expect(NotificationActionResult.sent.message == "Sent ✓")
        #expect(NotificationActionResult.allowed.message == "Allowed")
        #expect(NotificationActionResult.failure(URLError(.timedOut)) == .unavailable)
        #expect(NotificationActionResult.failure(QuickAnswer.Failure.status(403, "Not allowed")) == .rejected("Not allowed"))
        #expect(NotificationActionResult.deniedWithoutReply.message?.hasPrefix("Denied.") == true)
        #expect(NotificationActionResult.answerUnconfirmed.message == "Answer sent · Unconfirmed")
        #expect(NotificationActionResult.sentWithoutReply.message?.hasPrefix("Answer sent · Unconfirmed.") == true)
    }

    @Test func nextStepRepliesCarryTheirTurn() throws {
        #expect(NotificationCard.turn(of: "turn-42") == 42)
        #expect(NotificationCard.turn(of: "req-1") == nil)
        #expect(NotificationCard.turn(of: nil) == nil)
        // On the wire: `turn` is present for a button, absent for a typed reply (older Macs).
        let button = try JSONEncoder().encode(QuickAnswer.ReplyBody(text: "Ship it", turn: 42))
        #expect(String(decoding: button, as: UTF8.self).contains("\"turn\":42"))
        let typed = try JSONEncoder().encode(QuickAnswer.ReplyBody(text: "hi", turn: nil))
        #expect(!String(decoding: typed, as: UTF8.self).contains("turn"))
    }

    @Test func stepsAttachOnlyToTheirOwnTurn() throws {
        func brief(_ turn: String) throws -> QuickAnswer.Brief {
            try JSONDecoder().decode(QuickAnswer.Brief.self, from: Data("""
            {"agent":"Claude","repo":"r","status":"waiting","next_steps":["Ship it"]\(turn)}
            """.utf8))
        }
        #expect(NotificationCard.stepsBelong(to: 1, brief: try brief(",\"next_steps_turn\":1")))
        // Turn 2 finished after turn 1's notification: its choices are not turn 1's.
        #expect(!NotificationCard.stepsBelong(to: 1, brief: try brief(",\"next_steps_turn\":2")))
        // An older Mac can't refuse a stale choice: no buttons.
        #expect(!NotificationCard.stepsBelong(to: 1, brief: try brief("")))
        #expect(!NotificationCard.stepsBelong(to: nil, brief: try brief(",\"next_steps_turn\":1")))
        var card = card("TURN", info: ["session": "sid", "request": "turn-1"])
        card.apply(try brief(",\"next_steps_turn\":2"))
        #expect(card.steps.isEmpty)
    }
}
