import SwiftUI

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
    let installed: Bool
    let verified: Bool
    var id: String { agent }

    enum CodingKeys: String, CodingKey { case agent, windows, out, installed, verified }
    init(from d: Decoder) throws {
        let c = try d.container(keyedBy: CodingKeys.self)
        agent = try c.decode(String.self, forKey: .agent)
        windows = (try? c.decodeIfPresent([BudgetWindow].self, forKey: .windows)) ?? []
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
    enum CodingKeys: String, CodingKey {
        case kind, source, usedFraction = "used_fraction", resetsAtMs = "resets_at_ms", observedAtMs = "observed_at_ms"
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

enum BudgetText {
    static func date(_ ms: Int64) -> Date { Date(timeIntervalSince1970: Double(ms) / 1000) }

    static func source(_ s: String) -> String {
        switch s {
        case "karv": "Karv"
        case "codex-log": "Codex's log"
        case "claude-log": "Claude's transcript"
        case "session": "its session"
        default: s
        }
    }

    static func age(_ ms: Int64, now: Date) -> String {
        UsageText.compact(now.timeIntervalSince(date(ms))) + " ago"
    }

    /// "until Sat 09:00", "reset time not given".
    static func until(_ out: BudgetOut) -> String {
        guard let t = out.untilMs else { return "reset time not given" }
        return "until " + date(t).formatted(.dateTime.weekday(.abbreviated).hour().minute())
    }
}

// MARK: - Card

/// One row per agent: each window's % used, reset and source with its age, or
/// "out until …", or plainly unknown.
struct BudgetCard: View {
    let budget: Budget
    let now: Date

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("BUDGET").font(.caption.weight(.semibold)).tracking(1.2).foregroundStyle(.secondary)
            ForEach(budget.agents) { a in
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 6) {
                        if let k = a.kind { Circle().fill(Theme.color(for: k)).frame(width: 7, height: 7) }
                        Text(a.name).font(.subheadline.weight(.semibold))
                        if !a.installed {
                            Text("not seen").font(.caption2).foregroundStyle(.tertiary)
                        } else if !a.verified {
                            Text("not verified").font(.caption2).foregroundStyle(.tertiary)
                        }
                        Spacer()
                    }
                    if let out = a.out {
                        Label("Out of budget \(BudgetText.until(out))", systemImage: "exclamationmark.octagon")
                            .font(.caption).foregroundStyle(.red)
                        Text("\(out.message) · \(BudgetText.source(out.source)), \(BudgetText.age(out.seenAtMs, now: now))")
                            .font(.caption2).foregroundStyle(.tertiary).lineLimit(2)
                    }
                    ForEach(a.windows, id: \.kind) { w in
                        let reset = w.resetsAtMs.map(BudgetText.date)
                        let used = (reset.map { $0 <= now } ?? false) ? 0 : w.usedFraction
                        HStack(spacing: 8) {
                            Text(w.kind).font(.caption.monospaced()).frame(width: 52, alignment: .leading)
                            Bar(fraction: max(0, 1 - used), color: a.kind.map { Theme.color(for: $0) } ?? .gray)
                            Text(UsageText.percent(used) + " used").font(.caption.monospacedDigit())
                        }
                        Text(windowNote(w, reset: reset))
                            .font(.caption2).foregroundStyle(.tertiary)
                    }
                    if a.out == nil && a.windows.isEmpty {
                        Text("Unknown: no figures from Karv, its own logs or its sessions.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        }
        .padding(Theme.Spacing.lg)
        .frame(maxWidth: .infinity, alignment: .leading)
        .styrmanCard()
    }

    private func windowNote(_ w: BudgetWindow, reset: Date?) -> String {
        var s = ""
        if let reset {
            s = reset > now ? "resets in \(UsageText.compact(reset.timeIntervalSince(now))) · " : "reset since · "
        }
        return s + "\(BudgetText.source(w.source)), \(BudgetText.age(w.observedAtMs, now: now))"
    }
}

// MARK: - Session banner

/// Above a session whose agent hit its usage limit: until when, what it said, and
/// "Continue with …" for the other agents (most room first, when the Mac says).
struct OutOfBudgetBanner: View {
    @Environment(DaemonConnection.self) private var connection
    let summary: SessionSummary
    let out: BudgetOut
    @State private var sent = false

    private var others: [AgentKind] {
        let all: [AgentKind] = [.claude, .codex, .antigravity].filter { $0 != summary.agent }
        guard let budget = connection.budget else { return all }
        let now = Date()
        func room(_ k: AgentKind) -> Double {
            guard let a = budget.agents.first(where: { $0.kind == k }) else { return 0.5 }
            if let o = a.out, o.untilMs.map({ BudgetText.date($0) > now }) ?? true { return 0 }
            let used = a.windows.map { w in
                (w.resetsAtMs.map { BudgetText.date($0) <= now } ?? false) ? 0 : w.usedFraction
            }.max()
            return used.map { 1 - $0 } ?? 0.5
        }
        return all
            .filter { k in budget.agents.first(where: { $0.kind == k }).map { $0.installed && $0.verified } ?? false }
            .sorted { room($0) > room($1) }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label("Out of budget \(BudgetText.until(out))", systemImage: "exclamationmark.octagon.fill")
                .font(.subheadline.weight(.semibold))
            Text(out.message).font(.caption).foregroundStyle(.secondary).lineLimit(2)
            if !others.isEmpty {
                HStack(spacing: 8) {
                    ForEach(others, id: \.rawValue) { k in
                        Button("Continue with \(k.displayName)") {
                            sent = true
                            connection.handoff(summary.id, to: k)
                        }
                        .buttonStyle(.bordered).controlSize(.small)
                        .disabled(sent)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, Theme.Spacing.lg).padding(.vertical, 10)
        .background(.thinMaterial)
        .task { if connection.budget == nil { connection.refreshUsage() } }
    }
}
