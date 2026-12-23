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

    let outcome: String
    var bullets: [String] = []
    var checks: ChecksBrief?
    var spentCents: Int64?
    var spendPartial = false
    var limitCents: Int64?
    var decision: String?
    var choices: [String] = []
    var before: Picture?
    var after: Picture?

    private enum CodingKeys: String, CodingKey {
        case outcome, bullets, checks, decision, choices, before, after
        case spentCents = "spent_cents", spendPartial = "spend_partial", limitCents = "limit_cents"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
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

/// A report in a conversation, with what happened to its decision since.
struct GoalReportItem: Sendable, Hashable {
    let report: GoalReport
    /// The choice you sent after it.
    var answer: String?
    /// A newer report replaced it: no more buttons.
    var superseded = false

    var offersChoices: Bool { !report.choices.isEmpty && answer == nil && !superseded }
}
