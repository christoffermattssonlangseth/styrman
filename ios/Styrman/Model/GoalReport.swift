// The Lead's one-screen report of a finished goal (`goal_report` events): the
// Lead writes the prose and the decision, styrd fills in checks and cost.

import Foundation

struct GoalReport: Decodable, Sendable, Hashable {
    /// A before or after picture, kept like a shown file.
    struct Picture: Decodable, Sendable, Hashable {
        let file: String
        let name: String
        let mime: String
        let bytes: Int64

        func shared(_ caption: String) -> SharedFile {
            SharedFile(file: file, name: name, mime: mime, bytes: bytes, caption: caption)
        }
    }

    var reportId = ""
    let outcome: String
    var bullets: [String] = []
    var checks: ChecksBrief?
    var removals: Int?
    var spentCents: Int64?
    var spendPartial = false
    var limitCents: Int64?
    var decision: String?
    var choices: [String] = []
    var before: Picture?
    var after: Picture?

    private enum CodingKeys: String, CodingKey {
        case outcome, bullets, checks, removals, decision, choices, before, after
        case reportId = "report_id"
        case spentCents = "spent_cents", spendPartial = "spend_partial", limitCents = "limit_cents"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        reportId = (try? c.decodeIfPresent(String.self, forKey: .reportId)) ?? ""
        removals = try? c.decodeIfPresent(Int.self, forKey: .removals)
        outcome = try c.decode(String.self, forKey: .outcome)
        bullets = (try? c.decodeIfPresent([String].self, forKey: .bullets)) ?? []
        checks = try? c.decodeIfPresent(ChecksBrief.self, forKey: .checks)
        spentCents = try? c.decodeIfPresent(Int64.self, forKey: .spentCents)
        spendPartial = (try? c.decodeIfPresent(Bool.self, forKey: .spendPartial)) ?? false
        limitCents = try? c.decodeIfPresent(Int64.self, forKey: .limitCents)
        decision = try? c.decodeIfPresent(String.self, forKey: .decision)
        choices = (try? c.decodeIfPresent([String].self, forKey: .choices)) ?? []
        before = try? c.decodeIfPresent(Picture.self, forKey: .before)
        after = try? c.decodeIfPresent(Picture.self, forKey: .after)
    }

    /// "$3.10 of $10.00"; nil when neither spend nor limit is known.
    var costLine: String? {
        func money(_ cents: Int64) -> String { String(format: "$%lld.%02lld", cents / 100, cents % 100) }
        let line: String
        switch (spentCents, limitCents) {
        case let (spent?, limit?): line = "\(money(spent)) of \(money(limit))"
        case let (spent?, nil): line = money(spent)
        case let (nil, limit?): return "spend unknown, limit \(money(limit))"
        case (nil, nil): return nil
        }
        return spendPartial ? line + " (partly unknown)" : line
    }
}

/// What changed about a filed report (`goal_report_update`).
struct GoalReportUpdate: Decodable, Sendable, Hashable {
    let reportId: String
    var checks: ChecksBrief?
    var removals: Int?
    var answer: String?
    var closed = false

    private enum CodingKeys: String, CodingKey {
        case reportId = "report_id", checks, removals, answer, closed
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        reportId = try c.decode(String.self, forKey: .reportId)
        checks = try? c.decodeIfPresent(ChecksBrief.self, forKey: .checks)
        removals = try? c.decodeIfPresent(Int.self, forKey: .removals)
        answer = try? c.decodeIfPresent(String.self, forKey: .answer)
        closed = (try? c.decodeIfPresent(Bool.self, forKey: .closed)) ?? false
    }
}

/// A report in a conversation, with what happened to its decision since.
struct GoalReportItem: Sendable, Hashable {
    var report: GoalReport
    /// The choice the Mac took for it.
    var answer: String?
    /// The goal changed: the decision is off the table.
    var closed = false
    /// A newer report replaced it: no more buttons.
    var superseded = false

    var offersChoices: Bool { !report.choices.isEmpty && answer == nil && !closed && !superseded }

    mutating func apply(_ update: GoalReportUpdate) {
        report.checks = update.checks
        report.removals = update.removals
        answer = update.answer
        closed = update.closed
    }
}
