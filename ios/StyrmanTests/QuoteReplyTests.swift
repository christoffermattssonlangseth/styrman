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
}
