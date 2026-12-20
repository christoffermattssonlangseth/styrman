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
    var coverage: ClaimCoverage? = nil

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

struct ClaimCoverage: Codable, Sendable, Equatable, Identifiable {
    let claimerId: String
    let coverId: String
    let coverName: String
    let expiresMs: Int64

    var id: String { claimerId }
    var expires: Date { Date(timeIntervalSince1970: Double(expiresMs) / 1000) }
}

struct SetClaimCoverage: Encodable {
    let claimerId: String
    let coverId: String
    let expiresMs: Int64
}

struct CoverageSheetModel {
    static let maximumDuration: TimeInterval = 7 * 24 * 60 * 60

    enum Duration: String, CaseIterable {
        case halfHour = "30 min"
        case hour = "1 hour"
        case twoHours = "2 hours"
        case endOfDay = "End of day"
        case custom = "Custom"
    }

    var claimerId: String
    var coverId = ""
    var duration: Duration = .halfHour
    var customExpiry = Date.now.addingTimeInterval(30 * 60)

    func expiry(now: Date, calendar: Calendar = .current) -> Date {
        switch duration {
        case .halfHour: now.addingTimeInterval(30 * 60)
        case .hour: now.addingTimeInterval(60 * 60)
        case .twoHours: now.addingTimeInterval(120 * 60)
        case .endOfDay: calendar.dateInterval(of: .day, for: now)?.end ?? now
        case .custom: customExpiry
        }
    }

    func request(now: Date, calendar: Calendar = .current) -> SetClaimCoverage? {
        let until = expiry(now: now, calendar: calendar)
        let seconds = until.timeIntervalSince(now)
        guard !claimerId.isEmpty, !coverId.isEmpty, claimerId != coverId,
              seconds > 5 * 60, seconds <= Self.maximumDuration else { return nil }
        return SetClaimCoverage(claimerId: claimerId, coverId: coverId,
                                expiresMs: Int64(until.timeIntervalSince1970 * 1000))
    }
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
            return claim.claimedBy == myPersonId || claim.coverage?.coverId == myPersonId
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
