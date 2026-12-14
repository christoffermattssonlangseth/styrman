import Foundation
import Observation

enum QuoteReply {
    static func excerpt(from text: String) -> String? {
        let lines = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline)
        let normalized = lines.joined(separator: "\n")
        let leadingTrimmed = normalized.drop(while: \.isWhitespace)
        let trailingCount = leadingTrimmed.reversed().prefix(while: \.isWhitespace).count
        let trimmed = leadingTrimmed.dropLast(trailingCount)
        guard !trimmed.isEmpty else { return nil }

        // Leave room for the ellipsis. The byte limit also bounds unusually large
        // graphemes, for example a letter followed by thousands of combining marks.
        let characterLimit = 600
        let byteLimit = 4096
        var bytes = 0
        for (index, start) in trimmed.indices.enumerated() {
            let end = trimmed.index(after: start)
            bytes += trimmed[start..<end].utf8.count
            let last = end == trimmed.endIndex
            if bytes > byteLimit - (last ? 0 : 3) || (!last && index + 1 == characterLimit) {
                return String(trimmed[..<start]) + "…"
            }
        }
        return String(trimmed)
    }

    static func compose(excerpt: String?, text: String) -> String {
        guard let excerpt else { return text }
        let block = excerpt.components(separatedBy: "\n").map { "> " + $0 }.joined(separator: "\n")
        let followUp = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return followUp.isEmpty ? block : block + "\n\n" + followUp
    }

    static func selection(in text: String, ranges: [NSRange]) -> String? {
        let source = text as NSString
        let parts = ranges.compactMap { range -> String? in
            guard range.length > 0, range.location < source.length,
                  range.length <= source.length - range.location else { return nil }
            return source.substring(with: source.rangeOfComposedCharacterSequences(for: range))
        }
        return parts.isEmpty ? nil : parts.joined(separator: "\n")
    }
}

@MainActor
final class ComposerDrafts: Observable {
    static let standard = ComposerDrafts(defaults: .standard)

    private let defaults: UserDefaults?
    private var transientText: [String: String] = [:]
    private var quotes: [String: String] = [:]
    private var followUps: [String: FollowUpDraft] = [:]
    private let observation = ObservationRegistrar()

    init(defaults: UserDefaults?) {
        self.defaults = defaults
    }

    func text(for session: String) -> String {
        if let defaults { return defaults.string(forKey: "draft.\(session)") ?? "" }
        return transientText[session] ?? ""
    }

    func saveText(_ text: String, for session: String) {
        let value = text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : text
        if let defaults {
            defaults.set(value, forKey: "draft.\(session)")
        } else {
            transientText[session] = value
        }
    }

    func quote(for session: String) -> String? {
        observation.access(self, keyPath: \.quotes)
        if let defaults { return defaults.string(forKey: "draftQuote.\(session)") }
        return quotes[session]
    }

    func stageQuote(_ text: String, for session: String) {
        guard let excerpt = QuoteReply.excerpt(from: text) else { return }
        setQuote(excerpt, for: session)
    }

    func removeQuote(for session: String) {
        setQuote(nil, for: session)
    }

    func clearSentQuote(_ excerpt: String?, for session: String) {
        guard let excerpt, quote(for: session) == excerpt else { return }
        removeQuote(for: session)
    }

    func followUp(for session: String) -> FollowUpDraft? {
        observation.access(self, keyPath: \.followUps)
        guard let defaults else { return followUps[session] }
        guard let data = defaults.data(forKey: "draftFollowUp.\(session)") else { return nil }
        return try? PropertyListDecoder().decode(FollowUpDraft.self, from: data)
    }

    func saveFollowUp(_ draft: FollowUpDraft?, for session: String) {
        observation.withMutation(of: self, keyPath: \.followUps) {
            if let defaults {
                let key = "draftFollowUp.\(session)"
                if let draft {
                    if let data = try? PropertyListEncoder().encode(draft) { defaults.set(data, forKey: key) }
                } else {
                    defaults.removeObject(forKey: key)
                }
            } else {
                followUps[session] = draft
            }
        }
    }

    private func setQuote(_ excerpt: String?, for session: String) {
        observation.withMutation(of: self, keyPath: \.quotes) {
            if let defaults {
                defaults.set(excerpt, forKey: "draftQuote.\(session)")
            } else {
                quotes[session] = excerpt
            }
        }
    }
}
