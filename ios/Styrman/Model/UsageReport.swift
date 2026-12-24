import Foundation

// Estimated spend (Usage screen, a session's cost) and the routing rules (Settings › Routing).
// Everything here is additive on the phone protocol: an older Mac answers neither message and
// the screens say so.

/// Token counters of a session, a day or a model. `estimatedUsd` is the API-rate equivalent
/// of the priced part, not a subscription bill.
struct TokenUsage: Codable, Hashable, Sendable {
    var input: Int64 = 0
    var output: Int64 = 0
    var cacheRead: Int64 = 0
    var cacheWrite: Int64 = 0
    var estimatedUsd: Double?
    /// Some counted tokens have no configured price, so the estimate is a lower bound.
    var hasUnpricedModels: Bool = false

    private enum K: String, CodingKey { case tokens, estimatedUsd = "estimated_usd", hasUnpricedModels = "has_unpriced_models" }
    private enum T: String, CodingKey { case input, output, cacheRead = "cache_read", cacheWrite = "cache_write" }

    init(input: Int64 = 0, output: Int64 = 0, cacheRead: Int64 = 0, cacheWrite: Int64 = 0,
         estimatedUsd: Double? = nil, hasUnpricedModels: Bool = false) {
        self.input = input; self.output = output; self.cacheRead = cacheRead; self.cacheWrite = cacheWrite
        self.estimatedUsd = estimatedUsd; self.hasUnpricedModels = hasUnpricedModels
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: K.self)
        if let t = try? c.nestedContainer(keyedBy: T.self, forKey: .tokens) {
            input = (try? t.decode(Int64.self, forKey: .input)) ?? 0
            output = (try? t.decode(Int64.self, forKey: .output)) ?? 0
            cacheRead = (try? t.decode(Int64.self, forKey: .cacheRead)) ?? 0
            cacheWrite = (try? t.decode(Int64.self, forKey: .cacheWrite)) ?? 0
        }
        estimatedUsd = (try? c.decodeIfPresent(Double.self, forKey: .estimatedUsd)) ?? nil
        hasUnpricedModels = (try? c.decodeIfPresent(Bool.self, forKey: .hasUnpricedModels)) ?? false
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: K.self)
        var t = c.nestedContainer(keyedBy: T.self, forKey: .tokens)
        try t.encode(input, forKey: .input); try t.encode(output, forKey: .output)
        try t.encode(cacheRead, forKey: .cacheRead); try t.encode(cacheWrite, forKey: .cacheWrite)
        try c.encodeIfPresent(estimatedUsd, forKey: .estimatedUsd)
        if hasUnpricedModels { try c.encode(true, forKey: .hasUnpricedModels) }
    }

    var totalTokens: Int64 { input + output + cacheRead + cacheWrite }

    /// "≈ $1.20", or nil when nothing is priced yet (then nothing is shown rather than "$0").
    var estimateLabel: String? {
        guard let usd = estimatedUsd else { return nil }
        return CostFormat.estimate(usd, partial: hasUnpricedModels)
    }
}

enum CostFormat {
    /// "$1.20", "<$0.01", "$123": the money alone.
    static func dollars(_ usd: Double) -> String {
        if usd <= 0 { return "$0" }
        if usd < 0.01 { return "<$0.01" }
        if usd >= 100 { return "$\(Int(usd.rounded()))" }
        return "$" + String(format: "%.2f", usd)
    }

    /// "≈ $1.20" (a trailing "+" when some tokens have no price).
    static func estimate(_ usd: Double, partial: Bool = false) -> String {
        "≈ \(dollars(usd))" + (partial ? "+" : "")
    }

    /// "12.3k", "4.5M".
    static func tokens(_ n: Int64) -> String {
        switch n {
        case ..<1_000: "\(n)"
        case ..<1_000_000: String(format: "%.1fk", Double(n) / 1_000)
        default: String(format: "%.1fM", Double(n) / 1_000_000)
        }
    }

    static let note = "Estimated at API rates from the agents' transcripts. Not your subscription bill."
}

struct DayUsage: Decodable, Hashable, Sendable, Identifiable {
    /// `YYYY-MM-DD` in the phone's time zone.
    let date: String
    var usage: TokenUsage
    var id: String { date }

    /// "Thu 11", from the date text (no time zone involved).
    var shortLabel: String {
        let parts = date.split(separator: "-").compactMap { Int($0) }
        guard parts.count == 3 else { return date }
        var cal = Calendar(identifier: .gregorian)
        cal.timeZone = TimeZone(identifier: "UTC")!
        guard let d = cal.date(from: DateComponents(year: parts[0], month: parts[1], day: parts[2])) else { return date }
        let f = DateFormatter()
        f.calendar = cal; f.timeZone = cal.timeZone
        f.dateFormat = "EEE d"
        return f.string(from: d)
    }
}

struct ModelUsage: Decodable, Hashable, Sendable, Identifiable {
    let model: String?
    var usage: TokenUsage
    var id: String { model ?? "(unknown model)" }
    var name: String { model ?? "Unknown model" }
}

struct SessionCost: Decodable, Hashable, Sendable, Identifiable {
    let session: String
    let agent: AgentKind
    var model: String?
    var title: String?
    var usage: TokenUsage
    /// Why routing chose its model, when it did.
    var routingReason: String?
    var id: String { session }

    private enum K: String, CodingKey { case session, agent, model, title, usage, routingReason = "routing_reason" }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: K.self)
        session = try c.decode(String.self, forKey: .session)
        agent = try c.decode(AgentKind.self, forKey: .agent)
        model = try c.decodeIfPresent(String.self, forKey: .model)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        usage = try c.decode(TokenUsage.self, forKey: .usage)
        routingReason = try c.decodeIfPresent(String.self, forKey: .routingReason)
    }
}

/// One repo's spend on one Mac (worktrees already grouped under it by the Mac).
struct RepoSpend: Decodable, Hashable, Sendable, Identifiable {
    let name: String
    let path: String
    /// A normalised `origin` URL; the only thing that lets two Macs' repos be combined.
    var identity: String?
    var checkouts: Int = 1
    var claude = TokenUsage()
    var codex = TokenUsage()
    var other = TokenUsage()
    var sessions: [SessionCost] = []
    var id: String { path }

    private enum K: String, CodingKey { case name, path, identity, checkouts, claude, codex, other, sessions }

    init(name: String, path: String, identity: String? = nil, checkouts: Int = 1, claude: TokenUsage = .init(),
         codex: TokenUsage = .init(), other: TokenUsage = .init(), sessions: [SessionCost] = []) {
        self.name = name; self.path = path; self.identity = identity; self.checkouts = checkouts
        self.claude = claude; self.codex = codex; self.other = other; self.sessions = sessions
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: K.self)
        name = try c.decode(String.self, forKey: .name)
        path = (try? c.decodeIfPresent(String.self, forKey: .path)) ?? ""
        identity = try? c.decodeIfPresent(String.self, forKey: .identity)
        checkouts = (try? c.decodeIfPresent(Int.self, forKey: .checkouts)) ?? 1
        claude = (try? c.decodeIfPresent(TokenUsage.self, forKey: .claude)) ?? TokenUsage()
        codex = (try? c.decodeIfPresent(TokenUsage.self, forKey: .codex)) ?? TokenUsage()
        other = (try? c.decodeIfPresent(TokenUsage.self, forKey: .other)) ?? TokenUsage()
        sessions = try c.decodeIfPresent(Lossy<SessionCost>.self, forKey: .sessions)?.values ?? []
    }
}

struct UsageReport: Decodable, Equatable, Sendable {
    var days: [DayUsage] = []
    var models: [ModelUsage] = []
    var today: [SessionCost] = []
    var week: [SessionCost] = []
    /// Per repo since the phone's midnight / over 7 days (newer Macs only).
    var reposToday: [RepoSpend] = []
    var reposWeek: [RepoSpend] = []
    /// The Mac fills in the repo rows, so empty rows mean no usage rather than an older Mac.
    var reposReported = false

    private enum K: String, CodingKey {
        case days, models, today, week, reposToday = "repos_today", reposWeek = "repos_week", reposReported = "repos_reported"
    }

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: K.self)
        days = try c.decodeIfPresent(Lossy<DayUsage>.self, forKey: .days)?.values ?? []
        models = try c.decodeIfPresent(Lossy<ModelUsage>.self, forKey: .models)?.values ?? []
        today = try c.decodeIfPresent(Lossy<SessionCost>.self, forKey: .today)?.values ?? []
        week = try c.decodeIfPresent(Lossy<SessionCost>.self, forKey: .week)?.values ?? []
        reposToday = try c.decodeIfPresent(Lossy<RepoSpend>.self, forKey: .reposToday)?.values ?? []
        reposWeek = try c.decodeIfPresent(Lossy<RepoSpend>.self, forKey: .reposWeek)?.values ?? []
        reposReported = (try? c.decodeIfPresent(Bool.self, forKey: .reposReported)) ?? false
    }

    static func == (a: UsageReport, b: UsageReport) -> Bool {
        a.days == b.days && a.models == b.models && a.today == b.today && a.week == b.week
            && a.reposToday == b.reposToday && a.reposWeek == b.reposWeek && a.reposReported == b.reposReported
    }
}

/// What the Usage screen draws from a report: totals and bar scale.
struct UsageReportSummary: Equatable {
    let days: [DayUsage]
    let totalUsd: Double
    let todayUsd: Double
    /// The tallest day, for scaling bars (never 0).
    let maxDayUsd: Double
    let partial: Bool

    init(_ report: UsageReport) {
        days = report.days
        let costs = report.days.map { $0.usage.estimatedUsd ?? 0 }
        totalUsd = costs.reduce(0, +)
        todayUsd = costs.last ?? 0
        maxDayUsd = max(costs.max() ?? 0, 0.01)
        partial = report.days.contains { $0.usage.hasUnpricedModels }
    }

    /// 0...1 for a day's bar.
    func fraction(_ day: DayUsage) -> Double {
        min(1, max(0, (day.usage.estimatedUsd ?? 0) / maxDayUsd))
    }
}

// MARK: - Routing

enum RoutingBias: String, CaseIterable, Codable, Sendable, Identifiable {
    case light, balanced, strong
    var id: String { rawValue }
    var label: String { rawValue.capitalized }
    var explanation: String {
        switch self {
        case .light: "Routine edits use the small or medium model."
        case .balanced: "The earlier size guesses for routine work."
        case .strong: "Leans towards the medium or large model."
        }
    }
}

/// A work kind by its wire name ("hands-on-code" is sent as `hands_on_code`).
struct WorkKind: Hashable, Sendable, Identifiable, Codable {
    let rawValue: String
    var id: String { rawValue }

    init(rawValue: String) { self.rawValue = rawValue }
    init(from decoder: Decoder) throws { rawValue = try decoder.singleValueContainer().decode(String.self) }
    func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(rawValue)
    }

    var label: String {
        switch rawValue {
        case "drive": "Drive"
        case "plan_design": "Plan & design"
        case "security_review": "Security review"
        case "first_pass_review": "First-pass review"
        case "re_review": "Re-review"
        case "hands_on_code": "Hands-on code"
        case "docs_tests_small_fix": "Docs, tests, small fixes"
        case "classify_route": "Classify & route"
        case "context_pack": "Context pack"
        default: rawValue.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }
}

struct RoutingRow: Decodable, Hashable, Sendable, Identifiable {
    let kind: WorkKind
    let agent: AgentKind
    var model: String?
    var effort: String?
    /// An edited rule; otherwise the default.
    var overridden: Bool
    var id: String { kind.rawValue }

    private enum K: String, CodingKey { case kind, agent, model, effort, overridden }

    init(kind: WorkKind, agent: AgentKind, model: String?, effort: String?, overridden: Bool) {
        self.kind = kind; self.agent = agent; self.model = model; self.effort = effort; self.overridden = overridden
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: K.self)
        kind = try c.decode(WorkKind.self, forKey: .kind)
        agent = try c.decode(AgentKind.self, forKey: .agent)
        model = try c.decodeIfPresent(String.self, forKey: .model)
        effort = try c.decodeIfPresent(String.self, forKey: .effort)
        overridden = (try? c.decodeIfPresent(Bool.self, forKey: .overridden)) ?? false
    }

    /// "haiku, low effort", "default model".
    var choiceLabel: String {
        let m = model ?? "default model"
        guard let effort else { return m }
        return "\(m), \(effort) effort"
    }
}

struct RoutingView: Decodable, Equatable, Sendable {
    var rules: [RoutingRow]
    var bias: RoutingBias

    private enum K: String, CodingKey { case rules, bias }

    init(rules: [RoutingRow], bias: RoutingBias) { self.rules = rules; self.bias = bias }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: K.self)
        rules = try c.decodeIfPresent(Lossy<RoutingRow>.self, forKey: .rules)?.values ?? []
        bias = (try? c.decodeIfPresent(RoutingBias.self, forKey: .bias)) ?? .light
    }

    var hasOverrides: Bool { rules.contains { $0.overridden } }
}

/// The edit form of one rule: what the owner typed, turned into the message's strings.
struct RoutingDraft: Equatable {
    var agent: AgentKind
    var model: String
    var effort: String?

    init(row: RoutingRow) {
        agent = row.agent
        model = row.model ?? ""
        effort = row.effort
    }

    /// The agents routing has rules for.
    static let agents: [AgentKind] = [.claude, .codex, .antigravity]

    /// The efforts each agent's launch option takes (the daemon still validates).
    static func efforts(_ agent: AgentKind) -> [String] {
        switch agent {
        case .codex: ["minimal", "low", "medium", "high", "xhigh"]
        case .antigravity: ["low", "medium", "high"]
        default: ["low", "medium", "high", "xhigh", "max"]
        }
    }

    /// Empty means the agent's own default, which the daemon spells "default".
    var wireModel: String {
        let m = model.trimmingCharacters(in: .whitespacesAndNewlines)
        return m.isEmpty ? "default" : m
    }
    var wireEffort: String { effort ?? "default" }

    /// A different agent's efforts may not fit: drop one that does not.
    mutating func changeAgent(_ new: AgentKind) {
        agent = new
        if let e = effort, !Self.efforts(new).contains(e) { effort = nil }
    }
}
