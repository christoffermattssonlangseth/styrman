// Night runs: overnight explore and confirm experiments.
// Mirrors docs/night-runs.md (snake_case JSON over HTTP:
// GET /v1/nights, GET /v1/nights/{id}, POST /v1/nights/{id}/{lock|start|stop|apply|confirm}).

import Foundation

enum NightKind: String, Codable, Equatable, Hashable, Sendable {
    case confirm
    case explore

    var label: String {
        switch self {
        case .confirm: "Confirm"
        case .explore: "Explore"
        }
    }
}

enum NightState: String, Codable, Equatable, Hashable, Sendable {
    case planned
    case locked
    case building
    case frozen
    case evaluating
    case analysing
    case reported
    case stopped
    case failed

    var label: String {
        switch self {
        case .planned: "Planned"
        case .locked: "Locked"
        case .building: "Building"
        case .frozen: "Frozen"
        case .evaluating: "Evaluating"
        case .analysing: "Analysing"
        case .reported: "Reported"
        case .stopped: "Stopped"
        case .failed: "Failed"
        }
    }

    var isRunning: Bool {
        switch self {
        case .building, .frozen, .evaluating, .analysing: true
        default: false
        }
    }

    var isFinished: Bool {
        switch self {
        case .reported, .stopped, .failed: true
        default: false
        }
    }

    var canLock: Bool { self == .planned }
    var canStart: Bool { self == .locked }
    var canStop: Bool { isRunning }
}

enum NightVerdict: String, Codable, Equatable, Hashable, Sendable {
    case better
    case notBetter = "not_better"
    case worse
    case disqualified
    case incomplete

    var label: String {
        switch self {
        case .better: "Better"
        case .notBetter: "Not better"
        case .worse: "Worse"
        case .disqualified: "Disqualified"
        case .incomplete: "Incomplete"
        }
    }
}

struct NightMetricDelta: Codable, Equatable, Hashable, Sendable {
    let metric: String
    let delta: Double
    let ciLow: Double
    let ciHigh: Double
    let relative: Double?

    /// Plain-English signed change, e.g. "-9.4 seconds (-23%)".
    var summaryText: String {
        let sign = delta > 0 ? "+" : ""
        let absDelta = abs(delta)
        let formatted = absDelta >= 10 ? String(format: "%.1f", delta)
            : absDelta >= 0.1 ? String(format: "%.2f", delta)
            : String(format: "%.3f", delta)
        if let relative {
            let pct = Int((relative * 100).rounded())
            let pctSign = pct > 0 ? "+" : ""
            return "\(sign)\(formatted) \(metric) (\(pctSign)\(pct)%)"
        }
        return "\(sign)\(formatted) \(metric)"
    }

    /// Plain-English likely range, e.g. "-11.0 to -7.9".
    var likelyRangeText: String {
        let fmt: (Double) -> String = { v in
            abs(v) >= 10 ? String(format: "%.1f", v)
                : abs(v) >= 0.1 ? String(format: "%.2f", v)
                : String(format: "%.3f", v)
        }
        return "\(fmt(ciLow)) to \(fmt(ciHigh))"
    }
}

struct NightGuardrail: Codable, Equatable, Hashable, Identifiable, Sendable {
    let metric: String
    let delta: Double
    let ciLow: Double
    let ciHigh: Double
    let margin: Double
    let ok: Bool

    var id: String { metric }

    var changeText: String {
        let sign = delta > 0 ? "+" : ""
        let formatted = abs(delta) >= 0.1 ? String(format: "%.2f", delta) : String(format: "%.3f", delta)
        return "\(sign)\(formatted)"
    }
}

struct NightVariant: Codable, Equatable, Hashable, Identifiable, Sendable {
    let name: String
    let commit: String?
    let state: String
    let progress: Double
    let tasksDone: Int
    let tasksTotal: Int
    let verdict: NightVerdict?
    let primary: NightMetricDelta?
    let guardrails: [NightGuardrail]
    let disqualified: String?

    var id: String { name }
    var isBaseline: Bool { name.caseInsensitiveCompare("baseline") == .orderedSame }
    var isDisqualified: Bool { verdict == .disqualified || disqualified != nil || state == "disqualified" }
    var shortCommit: String? { commit.map { String($0.prefix(7)) } }
    var clampedProgress: Double { min(max(progress, 0), 1) }

    enum CodingKeys: String, CodingKey {
        case name, commit, state, progress, tasksDone, tasksTotal, verdict, primary, guardrails, disqualified
    }

    init(
        name: String,
        commit: String? = nil,
        state: String,
        progress: Double = 0,
        tasksDone: Int = 0,
        tasksTotal: Int = 0,
        verdict: NightVerdict? = nil,
        primary: NightMetricDelta? = nil,
        guardrails: [NightGuardrail] = [],
        disqualified: String? = nil
    ) {
        self.name = name
        self.commit = commit
        self.state = state
        self.progress = progress
        self.tasksDone = tasksDone
        self.tasksTotal = tasksTotal
        self.verdict = verdict
        self.primary = primary
        self.guardrails = guardrails
        self.disqualified = disqualified
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        commit = try c.decodeIfPresent(String.self, forKey: .commit)
        state = try c.decodeIfPresent(String.self, forKey: .state) ?? "planned"
        progress = try c.decodeIfPresent(Double.self, forKey: .progress) ?? 0
        tasksDone = try c.decodeIfPresent(Int.self, forKey: .tasksDone) ?? 0
        tasksTotal = try c.decodeIfPresent(Int.self, forKey: .tasksTotal) ?? 0
        verdict = try c.decodeIfPresent(NightVerdict.self, forKey: .verdict)
        primary = try c.decodeIfPresent(NightMetricDelta.self, forKey: .primary)
        guardrails = try c.decodeIfPresent([NightGuardrail].self, forKey: .guardrails) ?? []
        disqualified = try c.decodeIfPresent(String.self, forKey: .disqualified)
    }
}

struct NightStage: Codable, Equatable, Hashable, Identifiable, Sendable {
    let name: String
    let startedMs: Int64?
    let finishedMs: Int64?

    var id: String { name }
    var isDone: Bool { finishedMs != nil }
    var isRunning: Bool { startedMs != nil && finishedMs == nil }
    var label: String { name.capitalized }
}

struct NightLead: Codable, Equatable, Hashable, Identifiable, Sendable {
    let title: String
    let evidence: String
    let resultIds: [String]
    let branch: String?

    var id: String { "\(title)|\(branch ?? "")" }

    enum CodingKeys: String, CodingKey {
        case title, evidence, resultIds, branch
    }

    init(title: String, evidence: String, resultIds: [String] = [], branch: String? = nil) {
        self.title = title
        self.evidence = evidence
        self.resultIds = resultIds
        self.branch = branch
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        title = try c.decode(String.self, forKey: .title)
        evidence = try c.decodeIfPresent(String.self, forKey: .evidence) ?? ""
        resultIds = try c.decodeIfPresent([String].self, forKey: .resultIds) ?? []
        branch = try c.decodeIfPresent(String.self, forKey: .branch)
    }
}

struct NightDeadEnd: Codable, Equatable, Hashable, Identifiable, Sendable {
    let title: String
    let why: String

    var id: String { title }
}

struct NightNotebook: Codable, Equatable, Hashable, Sendable {
    let leads: [NightLead]
    let deadEnds: [NightDeadEnd]

    enum CodingKeys: String, CodingKey {
        case leads, deadEnds
    }

    init(leads: [NightLead] = [], deadEnds: [NightDeadEnd] = []) {
        self.leads = leads
        self.deadEnds = deadEnds
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        leads = try c.decodeIfPresent([NightLead].self, forKey: .leads) ?? []
        deadEnds = try c.decodeIfPresent([NightDeadEnd].self, forKey: .deadEnds) ?? []
    }
}

struct NightSummary: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let title: String
    let kind: NightKind
    let folder: String
    let machine: String
    let state: NightState
    let planSha256: String?
    let lockedMs: Int64?
    let startAtMs: Int64?
    let stopAtMs: Int64?
    let startedMs: Int64?
    let finishedMs: Int64?
    let variants: [NightVariant]
    let stages: [NightStage]
    let flakyTasks: Int?
    let holdoutTasks: Int?
    let reportResultId: String?
    let notebook: NightNotebook?

    var folderName: String {
        let trimmed = folder.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        let last = (trimmed as NSString).lastPathComponent
        return last.isEmpty ? folder : last
    }

    var shortFingerprint: String? {
        guard let sha = planSha256, !sha.isEmpty else { return nil }
        return String(sha.prefix(12))
    }

    var sortTimestampMs: Int64 {
        finishedMs ?? startedMs ?? startAtMs ?? lockedMs ?? 0
    }

    /// Winning variant(s) for confirm runs (never for explore runs).
    var winningVariants: [NightVariant] {
        guard kind == .confirm else { return [] }
        return variants.filter { !$0.isBaseline && $0.verdict == .better }
    }

    /// Short plain-English verdict or lead summary for list rows.
    var headlineVerdict: String? {
        if kind == .explore {
            if let nb = notebook, !nb.leads.isEmpty {
                return "\(nb.leads.count) \(nb.leads.count == 1 ? "lead" : "leads") (exploratory)"
            }
            return nil
        }
        let winners = winningVariants
        if !winners.isEmpty {
            let names = winners.map(\.name).joined(separator: ", ")
            return "\(names) \(winners.count == 1 ? "wins" : "win")"
        }
        let judged = variants.filter { !$0.isBaseline && $0.verdict != nil }
        guard !judged.isEmpty else { return nil }
        if judged.allSatisfy({ $0.verdict == .disqualified }) { return "All disqualified" }
        if judged.contains(where: { $0.verdict == .notBetter }) { return "No winner" }
        if judged.contains(where: { $0.verdict == .worse }) { return "Worse" }
        return "Incomplete"
    }

    enum CodingKeys: String, CodingKey {
        case id, name, title, kind, folder, machine, state
        case planSha256, lockedMs, startAtMs, stopAtMs, startedMs, finishedMs
        case variants, stages, flakyTasks, holdoutTasks, reportResultId, notebook
    }

    init(
        id: String, name: String, title: String, kind: NightKind, folder: String, machine: String,
        state: NightState, planSha256: String? = nil, lockedMs: Int64? = nil,
        startAtMs: Int64? = nil, stopAtMs: Int64? = nil, startedMs: Int64? = nil, finishedMs: Int64? = nil,
        variants: [NightVariant] = [], stages: [NightStage] = [],
        flakyTasks: Int? = nil, holdoutTasks: Int? = nil,
        reportResultId: String? = nil, notebook: NightNotebook? = nil
    ) {
        self.id = id; self.name = name; self.title = title; self.kind = kind
        self.folder = folder; self.machine = machine; self.state = state
        self.planSha256 = planSha256; self.lockedMs = lockedMs
        self.startAtMs = startAtMs; self.stopAtMs = stopAtMs
        self.startedMs = startedMs; self.finishedMs = finishedMs
        self.variants = variants; self.stages = stages
        self.flakyTasks = flakyTasks; self.holdoutTasks = holdoutTasks
        self.reportResultId = reportResultId; self.notebook = notebook
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        title = try c.decode(String.self, forKey: .title)
        kind = try c.decode(NightKind.self, forKey: .kind)
        folder = try c.decode(String.self, forKey: .folder)
        machine = try c.decode(String.self, forKey: .machine)
        state = try c.decode(NightState.self, forKey: .state)
        planSha256 = try c.decodeIfPresent(String.self, forKey: .planSha256)
        lockedMs = try c.decodeIfPresent(Int64.self, forKey: .lockedMs)
        startAtMs = try c.decodeIfPresent(Int64.self, forKey: .startAtMs)
        stopAtMs = try c.decodeIfPresent(Int64.self, forKey: .stopAtMs)
        startedMs = try c.decodeIfPresent(Int64.self, forKey: .startedMs)
        finishedMs = try c.decodeIfPresent(Int64.self, forKey: .finishedMs)
        variants = try c.decodeIfPresent([NightVariant].self, forKey: .variants) ?? []
        stages = try c.decodeIfPresent([NightStage].self, forKey: .stages) ?? []
        flakyTasks = try c.decodeIfPresent(Int.self, forKey: .flakyTasks)
        holdoutTasks = try c.decodeIfPresent(Int.self, forKey: .holdoutTasks)
        reportResultId = try c.decodeIfPresent(String.self, forKey: .reportResultId)
        notebook = try c.decodeIfPresent(NightNotebook.self, forKey: .notebook)
    }
}

struct NightDetail: Codable, Equatable, Hashable, Identifiable, Sendable {
    let id: String
    let name: String
    let title: String
    let kind: NightKind
    let folder: String
    let machine: String
    let state: NightState
    let planSha256: String?
    let lockedMs: Int64?
    let startAtMs: Int64?
    let stopAtMs: Int64?
    let startedMs: Int64?
    let finishedMs: Int64?
    let variants: [NightVariant]
    let stages: [NightStage]
    let flakyTasks: Int?
    let holdoutTasks: Int?
    let reportResultId: String?
    let notebook: NightNotebook?
    let planYaml: String?

    var summary: NightSummary {
        NightSummary(
            id: id, name: name, title: title, kind: kind, folder: folder, machine: machine,
            state: state, planSha256: planSha256, lockedMs: lockedMs,
            startAtMs: startAtMs, stopAtMs: stopAtMs, startedMs: startedMs, finishedMs: finishedMs,
            variants: variants, stages: stages, flakyTasks: flakyTasks, holdoutTasks: holdoutTasks,
            reportResultId: reportResultId, notebook: notebook
        )
    }

    var shortFingerprint: String? { summary.shortFingerprint }
    var folderName: String { summary.folderName }
    var winningVariants: [NightVariant] { summary.winningVariants }

    enum CodingKeys: String, CodingKey {
        case id, name, title, kind, folder, machine, state
        case planSha256, lockedMs, startAtMs, stopAtMs, startedMs, finishedMs
        case variants, stages, flakyTasks, holdoutTasks, reportResultId, notebook, planYaml
    }

    init(summary: NightSummary, planYaml: String? = nil) {
        self.id = summary.id; self.name = summary.name; self.title = summary.title
        self.kind = summary.kind; self.folder = summary.folder; self.machine = summary.machine
        self.state = summary.state; self.planSha256 = summary.planSha256; self.lockedMs = summary.lockedMs
        self.startAtMs = summary.startAtMs; self.stopAtMs = summary.stopAtMs
        self.startedMs = summary.startedMs; self.finishedMs = summary.finishedMs
        self.variants = summary.variants; self.stages = summary.stages
        self.flakyTasks = summary.flakyTasks; self.holdoutTasks = summary.holdoutTasks
        self.reportResultId = summary.reportResultId; self.notebook = summary.notebook
        self.planYaml = planYaml
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        title = try c.decode(String.self, forKey: .title)
        kind = try c.decode(NightKind.self, forKey: .kind)
        folder = try c.decode(String.self, forKey: .folder)
        machine = try c.decode(String.self, forKey: .machine)
        state = try c.decode(NightState.self, forKey: .state)
        planSha256 = try c.decodeIfPresent(String.self, forKey: .planSha256)
        lockedMs = try c.decodeIfPresent(Int64.self, forKey: .lockedMs)
        startAtMs = try c.decodeIfPresent(Int64.self, forKey: .startAtMs)
        stopAtMs = try c.decodeIfPresent(Int64.self, forKey: .stopAtMs)
        startedMs = try c.decodeIfPresent(Int64.self, forKey: .startedMs)
        finishedMs = try c.decodeIfPresent(Int64.self, forKey: .finishedMs)
        variants = try c.decodeIfPresent([NightVariant].self, forKey: .variants) ?? []
        stages = try c.decodeIfPresent([NightStage].self, forKey: .stages) ?? []
        flakyTasks = try c.decodeIfPresent(Int.self, forKey: .flakyTasks)
        holdoutTasks = try c.decodeIfPresent(Int.self, forKey: .holdoutTasks)
        reportResultId = try c.decodeIfPresent(String.self, forKey: .reportResultId)
        notebook = try c.decodeIfPresent(NightNotebook.self, forKey: .notebook)
        planYaml = try c.decodeIfPresent(String.self, forKey: .planYaml)
    }
}

struct NightList: Codable, Equatable, Sendable {
    let nights: [NightSummary]
}

struct NightApplyRequest: Codable, Equatable, Sendable {
    let variant: String
}

struct NightApplyResponse: Codable, Equatable, Sendable {
    let branch: String
}

struct NightConfirmRequest: Codable, Equatable, Sendable {
    let lead: Int
}

struct NightConfirmResponse: Codable, Equatable, Sendable {
    let name: String
    let planYaml: String
}

enum NightsJSON {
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
