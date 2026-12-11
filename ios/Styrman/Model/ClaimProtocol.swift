// Wire types for Team Inbox claims, notes, and hand-offs (see crates/styr-core/src/team.rs).

import Foundation

enum ClaimKind: String, Codable, Sendable, Hashable {
    case session
    case deck
    case task
    case adminRequest = "admin_request"

    var displayName: String {
        switch self {
        case .session: "Session"
        case .deck: "Card deck"
        case .task: "Task"
        case .adminRequest: "Admin request"
        }
    }
}

struct ClaimNote: Codable, Sendable, Identifiable, Equatable {
    let id: String
    let authorId: String
    let authorName: String
    let text: String
    let createdMs: Int64

    var createdDate: Date {
        Date(timeIntervalSince1970: Double(createdMs) / 1000)
    }
}

struct InboxClaim: Codable, Sendable, Identifiable, Equatable {
    let itemKind: ClaimKind
    let itemId: String
    let claimedBy: String
    let claimedByName: String
    let claimedMs: Int64
    let handedBy: String?
    let handedByName: String?
    let notes: [ClaimNote]

    var id: String { "\(itemKind.rawValue):\(itemId)" }

    var claimedDate: Date {
        Date(timeIntervalSince1970: Double(claimedMs) / 1000)
    }

    static func initials(for name: String) -> String {
        let parts = name
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .split(whereSeparator: { $0.isWhitespace })
        if parts.count >= 2 {
            return String(parts[0].prefix(1) + parts[1].prefix(1)).uppercased()
        }
        return String(name.trimmingCharacters(in: .whitespacesAndNewlines).prefix(2)).uppercased()
    }
}

struct InboxClaims: Codable, Sendable, Equatable {
    let claims: [InboxClaim]
}

struct ClaimItemRequest: Codable, Sendable, Equatable {
    let itemKind: ClaimKind
    let itemId: String
}

struct UnclaimItemRequest: Codable, Sendable, Equatable {
    let itemKind: ClaimKind
    let itemId: String
}

struct AddClaimNoteRequest: Codable, Sendable, Equatable {
    let itemKind: ClaimKind
    let itemId: String
    let text: String
}

struct HandOffRequest: Codable, Sendable, Equatable {
    let itemKind: ClaimKind
    let itemId: String
    let toPersonId: String
    let note: String?
}

/// Filter for the Team Inbox: Mine / Unclaimed / All.
enum InboxClaimFilter: String, CaseIterable, Identifiable, Sendable {
    case mine = "Mine"
    case unclaimed = "Unclaimed"
    case all = "All"

    var id: String { rawValue }

    func matches(claim: InboxClaim?, myPersonId: String?) -> Bool {
        switch self {
        case .all:
            return true
        case .unclaimed:
            return claim == nil
        case .mine:
            guard let claim, let myPersonId else { return false }
            return claim.claimedBy == myPersonId
        }
    }
}

enum ClaimsJSON {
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
