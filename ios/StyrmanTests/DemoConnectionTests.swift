import Testing
@testable import Styrman

@MainActor
struct DemoConnectionTests {
    @Test(arguments: ["allow-once", "deny"])
    func approvalResolves(option: String) throws {
        let demo = DemoConnection.machines()
        let connection = demo.current
        let session = "demo-approval"
        let timeline = connection.timeline(for: session)
        let permission = try #require(timeline.openPermissions.first)

        #expect(connection.resolvePermission(session: session, request: permission.request, option: option))
        #expect(timeline.openPermissions.isEmpty)
        #expect(connection.session(session)?.status == .waiting)
        #expect(connection.credentials == nil)
        #expect(demo.all.count == 1)
    }

    @Test func sendingAddsUserMessageAndReply() async throws {
        let connection = DaemonConnection(local: DemoConnection(replyDelay: .milliseconds(50)))
        let session = "demo-lead"
        let timeline = connection.timeline(for: session)
        let previousSequence = timeline.lastSeq

        #expect(connection.sendPrompt(session: session, text: "Check the delay bounds."))
        #expect(timeline.lastSeq == previousSequence + 1)
        #expect(timeline.items.contains {
            if case .user(_, "Check the delay bounds.", true, _) = $0 { return true }
            return false
        })
        try await Task.sleep(for: .milliseconds(50))
        for _ in 0..<20 where timeline.lastSeq == previousSequence + 1 {
            try await Task.sleep(for: .milliseconds(25))
        }
        #expect(timeline.lastSeq == previousSequence + 2)
        #expect(timeline.items.contains {
            if case .assistant(_, let text, _) = $0 { return text.contains("next pass") }
            return false
        })
        #expect(timeline.pending.isEmpty)
    }

    @Test func deckAnswersSurviveReopeningAndResetOnReentry() async throws {
        let connection = DemoConnection.machines().current
        let summary = try #require(connection.openDecks.first)
        let deck = try await connection.fetchDeck(summary.id)
        let first = try #require(deck.items.first)
        #expect(try await !connection.fetchDeckImage(deck.id, item: first.n).isEmpty)

        for item in deck.items {
            _ = try await connection.postDeckAnswer(deck.id, itemId: item.id, label: deck.labels.right)
        }
        let reopened = try await connection.fetchDeck(deck.id)
        #expect(reopened.items.allSatisfy { $0.label == deck.labels.right })
        #expect(reopened.state == .done)
        #expect(connection.openDecks.isEmpty)

        let fresh = try await DemoConnection.machines().current.fetchDeck(deck.id)
        #expect(fresh.answered == 0)
        #expect(fresh.state == .open)
    }
}
