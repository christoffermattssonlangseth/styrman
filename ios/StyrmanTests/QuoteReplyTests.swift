import Foundation
import Testing
@testable import Styrman

struct QuoteReplyTests {
    @Test(arguments: ["👩🏽‍💻", "e\u{301}"])
    func truncatesAtGraphemeBoundaries(grapheme: String) {
        let prefix = String(repeating: "a", count: 598)
        #expect(QuoteReply.excerpt(from: prefix + grapheme + "bc") == prefix + grapheme + "…")
        #expect(QuoteReply.excerpt(from: prefix + "b" + grapheme + "c") == prefix + "b…")

        let text = "a" + grapheme + "b"
        #expect(QuoteReply.selection(in: text, ranges: [NSRange(location: 2, length: 1)]) == grapheme)
    }

    @Test func boundsTheExcerpt() {
        let exact = String(repeating: "a", count: 600)
        #expect(QuoteReply.excerpt(from: exact) == exact)
        #expect(QuoteReply.excerpt(from: exact + "b") == String(exact.dropLast()) + "…")
        #expect(QuoteReply.excerpt(from: " \r\n\t") == nil)
        #expect(QuoteReply.excerpt(from: "e" + String(repeating: "\u{301}", count: 4096)) == "…")
    }

    @Test func promptContainsExactlyThePreviewedExcerpt() throws {
        let preview = try #require(QuoteReply.excerpt(from: "First\r\n\r\n  indented\r\n" + String(repeating: "x", count: 600)))
        let prompt = QuoteReply.compose(excerpt: preview, text: "What about this?")
        let quoted = try #require(prompt.components(separatedBy: "\n\n").first)
        #expect(quoted.components(separatedBy: "\n").map { $0.dropFirst(2) }.joined(separator: "\n") == preview)
        #expect(prompt.hasSuffix("…\n\nWhat about this?"))
        #expect(QuoteReply.compose(excerpt: "First", text: "") == "> First")
        #expect(QuoteReply.compose(excerpt: nil, text: " Plain draft ") == " Plain draft ")
    }

    @MainActor @Test func stagesAndRestoresEachSessionSeparately() throws {
        let suite = "QuoteReplyTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }

        let drafts = ComposerDrafts(defaults: defaults)
        defaults.set("Existing draft", forKey: "draft.alpha")
        drafts.stageQuote("First reply", for: "alpha")
        drafts.saveText("Another draft", for: "beta")
        drafts.stageQuote("Second reply", for: "beta")

        let reopened = ComposerDrafts(defaults: try #require(UserDefaults(suiteName: suite)))
        #expect(reopened.text(for: "alpha") == "Existing draft")
        #expect(reopened.quote(for: "alpha") == "First reply")
        #expect(reopened.text(for: "beta") == "Another draft")
        #expect(reopened.quote(for: "beta") == "Second reply")

        reopened.stageQuote("Replacement", for: "alpha")
        reopened.clearSentQuote("First reply", for: "alpha")
        #expect(reopened.quote(for: "alpha") == "Replacement")
        reopened.clearSentQuote("Replacement", for: "alpha")
        #expect(reopened.quote(for: "alpha") == nil)
        #expect(reopened.text(for: "alpha") == "Existing draft")
        #expect(reopened.quote(for: "beta") == "Second reply")
    }

    @MainActor @Test func queuedQuoteKeepsItsTextAndPromptIDAfterRelaunchAndRetry() throws {
        let suite = "QuoteOutboxTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let credentials = Credentials(
            wsURL: try #require(URL(string: "ws://localhost/v1/ws")),
            token: "test", deviceId: suite, host: "Test Mac"
        )
        let text = QuoteReply.compose(excerpt: "First line\n👩🏽‍💻", text: "What about this?")
        var offline: DaemonConnection? = DaemonConnection(credentials: credentials, outboxDefaults: defaults)
        #expect(offline?.sendPrompt(session: "s", text: text) == true)
        let queued = try #require(offline?.existingTimeline(for: "s")?.pending.first)
        #expect(queued.outbox)
        offline = nil

        let peer = QuotePromptReceiver()
        let reopened = DaemonConnection(local: peer, credentials: credentials, outboxDefaults: defaults)
        let timeline = try #require(reopened.existingTimeline(for: "s"))
        timeline.isLive = true // The history is caught up and the subscription is ready.
        reopened.resendPendingPrompts(session: "s")
        #expect(timeline.pending.first?.unconfirmed == true)
        peer.acceptsPrompts = true
        reopened.resendPendingPrompts(session: "s")

        #expect(peer.prompts.count == 2)
        for prompt in peer.prompts {
            #expect(prompt.session == "s")
            #expect(prompt.text == text)
            #expect(prompt.id == queued.wireId)
        }
        #expect(timeline.pending.first?.queued == true)
        #expect(!timeline.hasResendable)
    }
}

@MainActor
private final class QuotePromptReceiver: LocalDaemon {
    let host = "Test Mac"
    var acceptsPrompts = false
    var prompts: [(session: String, text: String, id: String?)] = []

    func start(on connection: DaemonConnection) {}

    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool {
        guard case .sendPrompt(let session, let text, let id) = message else { return false }
        prompts.append((session, text, id))
        if acceptsPrompts {
            connection.receiveLocal(.promptQueued(session: session, text: text, position: 1, id: id))
        }
        return acceptsPrompts
    }

    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) {
        (Data(), 404)
    }
}
