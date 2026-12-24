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

/// One approval for a goal's routine steps (styr_core::phone::GoalPermit).
struct GoalPermit: Codable, Hashable, Sendable {
    enum State: String, Codable, Sendable {
        case proposed, granted, declined, revoked, ended, unknown

        init(from decoder: Decoder) throws {
            self = State(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .unknown
        }
    }

    struct Answer: Codable, Hashable, Sendable {
        let session: String
        let atMs: Int64
        let action: String

        enum CodingKeys: String, CodingKey {
            case session, action
            case atMs = "at_ms"
        }
    }

    let id: String
    let state: State
    let checks: [String]
    let proposedMs: Int64
    let answered: Int
    let recent: [Answer]

    enum CodingKeys: String, CodingKey {
        case id, state, checks, answered, recent
        case proposedMs = "proposed_ms"
    }

    init(id: String, state: State, checks: [String], proposedMs: Int64, answered: Int = 0, recent: [Answer] = []) {
        self.id = id
        self.state = state
        self.checks = checks
        self.proposedMs = proposedMs
        self.answered = answered
        self.recent = recent
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        state = try c.decode(State.self, forKey: .state)
        checks = try c.decodeIfPresent([String].self, forKey: .checks) ?? []
        proposedMs = try c.decode(Int64.self, forKey: .proposedMs)
        answered = try c.decodeIfPresent(Int.self, forKey: .answered) ?? 0
        recent = try c.decodeIfPresent([Answer].self, forKey: .recent) ?? []
    }

    /// The state as shown: nothing stays open once the goal's lead ended.
    func state(leadEnded: Bool) -> State {
        leadEnded && (state == .proposed || state == .granted) ? .ended : state
    }

    /// What helpers may do, one line each. The daemon allows exactly this (goal_permit.rs `covers`).
    var allowances: [String] {
        ["Edit files in their own worktree", "Commit there (git add, git commit -m)"]
            + checks.map { "Run exactly: \($0)" }
    }

    static func statusLine(_ state: State, answered: Int) -> String {
        let count = answered == 1 ? "1 request answered" : "\(answered) requests answered"
        return switch state {
        case .proposed: "Waiting for you"
        case .granted: answered == 0 ? "Allowed for this goal" : "Allowed for this goal · \(count)"
        case .declined: "Declined"
        case .revoked: answered == 0 ? "Revoked" : "Revoked · \(count)"
        case .ended, .unknown: answered == 0 ? "Ended" : "Ended · \(count)"
        }
    }
}

struct GoalSpend {
    private let lead: [TokenUsage]
    private let helpers: [TokenUsage]
    private let helperCount: Int

    init(lead: String, members: [SessionSummary], priorLeads: [String] = []) {
        let leads = Set([lead] + priorLeads)
        self.lead = members.filter { leads.contains($0.id) }.compactMap(\.tokenUsage)
        let helpers = members.filter { !leads.contains($0.id) }
        self.helpers = helpers.compactMap(\.tokenUsage)
        helperCount = helpers.count
    }

    var totalTokens: Int64 {
        (lead + helpers).reduce(0) { $0 + $1.totalTokens }
    }

    var line: String {
        let usage = lead + helpers
        let count = helperCount == 1 ? "1 helper" : "\(helperCount) helpers"
        let unknown = usage.contains(where: \.hasUnpricedModels) ? " · spend partly unknown" : ""
        return "Goal: \(amount(usage)) · lead \(amount(lead)) · \(count) \(amount(helpers))\(unknown)"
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
    /// Weekly pace, gear and keep-free rule; set from the `usage` message, not this object.
    var pace: PacePlan? = nil
    enum CodingKeys: String, CodingKey { case agents, atMs = "at_ms" }
}

/// What the Mac says about the week's pace: the gear helpers run in, one forecast per
/// agent with enough data, and the temporary keep-free rule.
struct PacePlan: Decodable, Sendable, Equatable {
    /// "normal", "eco" or "auto" (what was chosen).
    let gear: String
    /// "normal" or "eco" (what is in force).
    let effective: String
    var forecasts: [PaceForecast] = []
    let free: KeepFreeRule?
}

struct PaceForecast: Decodable, Sendable, Equatable, Identifiable {
    let agent: String
    let exhaustsAtMs: Int64?
    let resetsAtMs: Int64
    var id: String { agent }
    enum CodingKeys: String, CodingKey {
        case agent, exhaustsAtMs = "exhausts_at_ms", resetsAtMs = "resets_at_ms"
    }

    /// "Claude: at this pace, empty Thu 14:00, resets Sat 09:00."
    func sentence(clock: (Int64) -> String) -> String {
        let name = agent == "claude" ? "Claude" : agent == "codex" ? "Codex" : agent
        if let empty = exhaustsAtMs {
            return "\(name): at this pace, empty \(clock(empty)), resets \(clock(resetsAtMs))."
        }
        return "\(name): at this pace, lasts until it resets \(clock(resetsAtMs))."
    }
}

struct KeepFreeRule: Decodable, Sendable, Equatable {
    let claudePercent: Int
    let codexPercent: Int
    let untilMs: Int64
    enum CodingKeys: String, CodingKey {
        case claudePercent = "claude_percent", codexPercent = "codex_percent", untilMs = "until_ms"
    }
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
