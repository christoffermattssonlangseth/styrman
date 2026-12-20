// Budget model (styr_core::budget), shared by the iOS and native Mac apps.

import Foundation

extension ToolInfo {
    var isGoalReserveApproval: Bool { name == "Goal review reserve" }
}

struct GoalBudget: Codable, Hashable, Sendable {
    let limitCents: Int64?
    let reservePercent: Int

    enum CodingKeys: String, CodingKey {
        case limitCents = "limit_cents"
        case reservePercent = "reserve_percent"
    }

    var summary: String {
        guard let limitCents else { return "No goal limit" }
        let dollars = (Decimal(limitCents) / 100).formatted(.currency(code: "USD"))
        return "Limit \(dollars) · \(reservePercent)% review reserve"
    }
}

struct GoalSpend {
    private let lead: TokenUsage?
    private let helpers: [TokenUsage]
    private let helperCount: Int

    init(lead: String, members: [SessionSummary]) {
        self.lead = members.first { $0.id == lead }?.tokenUsage
        let helpers = members.filter { $0.id != lead }
        self.helpers = helpers.compactMap(\.tokenUsage)
        helperCount = helpers.count
    }

    var totalTokens: Int64 {
        helpers.reduce(lead?.totalTokens ?? 0) { $0 + $1.totalTokens }
    }

    var line: String {
        let leadUsage = lead.map { [$0] } ?? []
        let count = helperCount == 1 ? "1 helper" : "\(helperCount) helpers"
        return "Goal: \(amount(leadUsage + helpers)) · lead \(amount(leadUsage)) · \(count) \(amount(helpers))"
    }

    private func amount(_ usages: [TokenUsage]) -> String {
        let priced = usages.compactMap(\.estimatedUsd)
        let partial = usages.contains(where: \.hasUnpricedModels)
        if priced.isEmpty && partial { return "unpriced" }
        return CostFormat.dollars(priced.reduce(0, +)) + (partial ? "+" : "")
    }
}

// MARK: - Model (styr_core::budget)

/// Each agent's budget, from every source styrd can read: Karv's export, Codex's
/// logs, and the "usage limit reached" messages agents show.
struct Budget: Decodable, Sendable {
    let atMs: Int64
    let agents: [AgentBudget]
    enum CodingKeys: String, CodingKey { case agents, atMs = "at_ms" }
}

struct AgentBudget: Decodable, Sendable, Identifiable {
    let agent: String
    let windows: [BudgetWindow]
    let out: BudgetOut?
    let probeOkMs: Int64?
    let installed: Bool
    let verified: Bool
    var id: String { agent }

    enum CodingKeys: String, CodingKey { case agent, windows, out, installed, verified, probeOkMs = "probe_ok_ms" }
    init(from d: Decoder) throws {
        let c = try d.container(keyedBy: CodingKeys.self)
        agent = try c.decode(String.self, forKey: .agent)
        windows = (try? c.decodeIfPresent([BudgetWindow].self, forKey: .windows)) ?? []
        probeOkMs = try c.decodeIfPresent(Int64.self, forKey: .probeOkMs)
        out = try? c.decodeIfPresent(BudgetOut.self, forKey: .out)
        installed = (try? c.decodeIfPresent(Bool.self, forKey: .installed)) ?? false
        verified = (try? c.decodeIfPresent(Bool.self, forKey: .verified)) ?? false
    }

    var name: String {
        switch agent {
        case "claude": "Claude"
        case "codex": "Codex"
        case "agy": "agy"
        default: agent
        }
    }

    var kind: AgentKind? {
        switch agent {
        case "claude": .claude
        case "codex": .codex
        case "agy": .antigravity
        default: nil
        }
    }
}

struct BudgetWindow: Decodable, Sendable {
    let kind: String
    let usedFraction: Double
    let resetsAtMs: Int64?
    let source: String
    let observedAtMs: Int64
    let confidence: String?
    enum CodingKeys: String, CodingKey {
        case kind, source, confidence, usedFraction = "used_fraction", resetsAtMs = "resets_at_ms", observedAtMs = "observed_at_ms"
    }
}

struct BudgetOut: Codable, Sendable, Hashable {
    let untilMs: Int64?
    let seenAtMs: Int64
    let message: String
    let source: String
    enum CodingKeys: String, CodingKey {
        case message, source, untilMs = "until_ms", seenAtMs = "seen_at_ms"
    }
}
