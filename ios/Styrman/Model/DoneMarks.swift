// Done marks: a finished answer the owner cleared, saved on its Mac against the exact turn.
// Shared by the iPhone, Catalyst and native Mac apps.

import Foundation

/// A finished answer cleared on a Mac (`ServerMsg.doneMarks`).
struct DoneMark: Decodable, Equatable, Sendable {
    let session: String
    /// The session's `spokeMs` when it was cleared.
    let turnMs: Int64
    var markedMs: Int64 = 0
    /// The failed checks run showing when it was cleared.
    var failedRun: String?

    enum CodingKeys: String, CodingKey {
        case session, turnMs = "turn_ms", markedMs = "marked_ms", failedRun = "failed_run"
    }

    init(session: String, turnMs: Int64, markedMs: Int64 = 0, failedRun: String? = nil) {
        self.session = session
        self.turnMs = turnMs
        self.markedMs = markedMs
        self.failedRun = failedRun
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        session = try c.decode(String.self, forKey: .session)
        turnMs = try c.decode(Int64.self, forKey: .turnMs)
        markedMs = (try? c.decodeIfPresent(Int64.self, forKey: .markedMs)) ?? 0
        failedRun = (try? c.decodeIfPresent(String.self, forKey: .failedRun)) ?? nil
    }
}

extension SessionSummary {
    /// When the latest answer or question arrived: what Done is saved against. A title
    /// change moves `updatedMs` but not this.
    var doneTurnMs: Int64 { spokeMs ?? updatedMs }
}

enum DoneRule {
    /// The failed checks run showing now, if any: remembered by a mark so a different
    /// failure surfaces the answer again.
    static func failedRun(of session: SessionSummary) -> String? {
        guard let checks = session.checks, checks.isBad else { return nil }
        return checks.run
    }

    /// Whether a mark for `turnMs` (with the failed run it saw) hides `session`: only its own
    /// turn, and not a failed check it hadn't seen.
    static func hides(turnMs: Int64, failedRun: String?, session: SessionSummary) -> Bool {
        guard session.doneTurnMs <= turnMs else { return false }
        if let now = Self.failedRun(of: session), now != failedRun { return false }
        return true
    }
}
