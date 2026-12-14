// Wire types for Card Decks (see docs/card-deck.md).

import Foundation

enum DeckState: String, Codable, Sendable, Equatable {
    case open
    case done
    case cancelled
    case expired
}

struct DeckLabels: Codable, Sendable, Equatable {
    let right: String
    let left: String
    let up: String?
}

struct DeckSummary: Codable, Sendable, Identifiable, Equatable {
    let id: String
    let title: String
    let source: String
    let folder: String
    let state: DeckState
    let answered: Int
    let total: Int
    let createdMs: Int64
    let labels: DeckLabels

    var remaining: Int {
        max(0, total - answered)
    }

    /// Compact Inbox / session-list line: "Pictor · Batch 12 · 28 to go".
    var summaryLine: String {
        let countText = remaining > 0 ? "\(remaining) to go" : "Done · tap to change answers"
        return "\(source) · \(title) · \(countText)"
    }
}

struct DeckItem: Codable, Sendable, Identifiable, Equatable {
    let n: Int
    let id: String
    let caption: String?
    let hasContext: Bool
    var label: String?

    /// Non-empty trimmed caption, if any.
    var displayCaption: String? {
        guard let raw = caption?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        return raw
    }

    /// True if the item already has a real answer (not nil and not "unset").
    var isAnswered: Bool {
        guard let label, !label.isEmpty, label != "unset" else { return false }
        return true
    }
}

struct DeckDetail: Codable, Sendable, Identifiable, Equatable {
    let id: String
    let title: String
    let source: String
    let folder: String
    let state: DeckState
    let answered: Int
    let total: Int
    let createdMs: Int64
    let labels: DeckLabels
    let items: [DeckItem]

    var summary: DeckSummary {
        DeckSummary(
            id: id,
            title: title,
            source: source,
            folder: folder,
            state: state,
            answered: answered,
            total: total,
            createdMs: createdMs,
            labels: labels
        )
    }

    /// Index of the first item that hasn't been answered yet (for resume).
    var firstUnansweredIndex: Int {
        items.firstIndex(where: { !$0.isAnswered }) ?? items.count
    }
}

struct DeckList: Codable, Sendable, Equatable {
    let decks: [DeckSummary]
}

struct DeckAnswerRequest: Codable, Sendable, Equatable {
    let id: String
    let label: String
}

struct DeckAnswerResponse: Codable, Sendable, Equatable {
    let answered: Int
    let total: Int
    let state: DeckState
}

struct DeckShareRequest: Encodable, Sendable {
    let expiresDays: Int
}

enum DeckFunnelState: String, Decodable, Sendable {
    case on
    case off
    case unknown
}

struct DeckShareResponse: Decodable, Sendable {
    let url: URL
    let expiresMs: Int64
    let funnel: DeckFunnelState
}

struct DeckFunnelResponse: Decodable, Sendable {
    let funnel: DeckFunnelState
}

struct DeckFunnelApproval: Decodable, LocalizedError, Sendable {
    let error: String
    let url: URL?

    var errorDescription: String? { error }
}

struct DeckUnshareResponse: Decodable, Sendable {
    let revoked: Bool
}

enum DeckJSON {
    static var decoder: JSONDecoder {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }

    static var encoder: JSONEncoder {
        let e = JSONEncoder()
        e.keyEncodingStrategy = .convertToSnakeCase
        return e
    }
}
