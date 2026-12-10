// Budget model (styr_core::budget), shared by the iOS and native Mac apps.

import Foundation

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
