import Foundation

// The "All Macs" spending view: every Mac's per-repo report merged into one row per repo.
// Pure functions over decoded reports, so the merge rules are testable without connections.
//
// Merge rule: two Macs' repos are one row only when both report the same normalised `origin`
// URL. A repo without a remote (or with a different one) stays a row of its own per Mac, even
// when the folder names are equal: identical names may be unrelated repos.

enum SpendPeriod: String, CaseIterable, Identifiable {
    case today = "Today"
    case week = "7 days"
    var id: String { rawValue }
}

/// What the view knows of one Mac.
struct MacSpendInput: Equatable {
    var machineID: String
    var machine: String
    var online: Bool
    /// The Mac has not answered the usage request (yet), or does not know it.
    var report: UsageReport?
    var unsupported = false
    /// The report arrived on the current connection (not kept from before a reconnect).
    var fresh = true
    /// The phone's date, `YYYY-MM-DD`: a report whose last day differs is from another day.
    var today: String? = nil
}

struct MergedSession: Identifiable, Hashable {
    let machineID: String
    let machine: String
    let cost: SessionCost
    var id: String { machineID + "/" + cost.session }
}

struct MergedRepo: Identifiable, Hashable {
    let id: String
    var name: String
    /// Names of the Macs this repo's usage came from.
    var machines: [String]
    var checkouts: Int
    var claude: TokenUsage
    var codex: TokenUsage
    var other: TokenUsage
    /// Costliest first (at most 5 per Mac).
    var sessions: [MergedSession]
    /// The same repo was matched across Macs by its remote.
    var combined: Bool { machines.count > 1 }

    var totalUsd: Double { [claude, codex, other].compactMap(\.estimatedUsd).reduce(0, +) }
    var unpriced: Bool { claude.hasUnpricedModels || codex.hasUnpricedModels || other.hasUnpricedModels }
}

struct AllMacsSpend: Equatable {
    var repos: [MergedRepo]
    /// Macs whose numbers are missing or old, by name and why. A non-empty list means partial totals.
    var gaps: [String]
    var claudeUsd: Double
    var codexUsd: Double
    var totalUsd: Double
    var unpriced: Bool
    var partial: Bool { !gaps.isEmpty || unpriced }

    init(_ macs: [MacSpendInput], period: SpendPeriod) {
        var rows: [String: MergedRepo] = [:]
        var order: [String] = []
        var gaps: [String] = []
        for mac in macs {
            if mac.unsupported {
                gaps.append("\(mac.machine): update it to include its repos")
                continue
            }
            guard let report = mac.report else {
                gaps.append("\(mac.machine): \(mac.online ? "no answer yet" : "offline")")
                continue
            }
            // An older Mac does not say it fills in the repo rows.
            if !report.reposReported {
                gaps.append("\(mac.machine): update it to include its repos")
                continue
            }
            // Numbers from another day are not today's (or this week's): leave them out.
            if let today = mac.today, let last = report.days.last?.date, last != today {
                gaps.append("\(mac.machine): refreshing, numbers are from \(last)")
                continue
            }
            if !mac.online { gaps.append("\(mac.machine): offline, last known numbers") }
            else if !mac.fresh { gaps.append("\(mac.machine): refreshing") }
            for repo in period == .today ? report.reposToday : report.reposWeek {
                let key = repo.identity.map { "remote:" + $0 } ?? "mac:\(mac.machineID):\(repo.path)"
                let sessions = repo.sessions.map { MergedSession(machineID: mac.machineID, machine: mac.machine, cost: $0) }
                if var row = rows[key] {
                    row.machines.append(mac.machine)
                    row.checkouts += repo.checkouts
                    row.claude = Self.add(row.claude, repo.claude)
                    row.codex = Self.add(row.codex, repo.codex)
                    row.other = Self.add(row.other, repo.other)
                    row.sessions += sessions
                    rows[key] = row
                } else {
                    order.append(key)
                    rows[key] = MergedRepo(id: key, name: repo.name, machines: [mac.machine], checkouts: repo.checkouts,
                                           claude: repo.claude, codex: repo.codex, other: repo.other, sessions: sessions)
                }
            }
        }
        var merged = order.compactMap { rows[$0] }
        for i in merged.indices {
            merged[i].sessions.sort { ($0.cost.usage.estimatedUsd ?? -1) > ($1.cost.usage.estimatedUsd ?? -1) }
            merged[i].sessions = Array(merged[i].sessions.prefix(5))
        }
        merged.sort { a, b in a.totalUsd != b.totalUsd ? a.totalUsd > b.totalUsd : a.name < b.name }
        repos = merged
        self.gaps = gaps
        claudeUsd = merged.map { $0.claude.estimatedUsd ?? 0 }.reduce(0, +)
        codexUsd = merged.map { $0.codex.estimatedUsd ?? 0 }.reduce(0, +)
        totalUsd = merged.map(\.totalUsd).reduce(0, +)
        unpriced = merged.contains(where: \.unpriced)
    }

    static func add(_ a: TokenUsage, _ b: TokenUsage) -> TokenUsage {
        var out = TokenUsage(input: a.input + b.input, output: a.output + b.output,
                             cacheRead: a.cacheRead + b.cacheRead, cacheWrite: a.cacheWrite + b.cacheWrite)
        if a.estimatedUsd != nil || b.estimatedUsd != nil { out.estimatedUsd = (a.estimatedUsd ?? 0) + (b.estimatedUsd ?? 0) }
        out.hasUnpricedModels = a.hasUnpricedModels || b.hasUnpricedModels
        return out
    }

    /// Quota readings across Macs. Two Macs' readings are one only when they describe the same
    /// provider, plan and windows (same reset times), which separate accounts do not share;
    /// of those the freshest is shown. Anything else is its own reading, named by its Mac.
    static func freshestQuota(_ readings: [(machine: String, providers: [UsageProvider])]) -> [(machine: String, provider: UsageProvider)] {
        var best: [String: (machine: String, provider: UsageProvider)] = [:]
        for r in readings {
            for p in r.providers {
                let key = ([p.id, p.planName ?? ""] + p.windows.map { "\($0.title)@\($0.resetsAtMs)" }).joined(separator: "|")
                if best[key].map({ p.observedAtMs > $0.provider.observedAtMs }) ?? true { best[key] = (r.machine, p) }
            }
        }
        return best.values.sorted { ($0.provider.id, $0.machine) < ($1.provider.id, $1.machine) }
    }
}
