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

/// One explore attempt: an agent on its own branch, trying a direction or an idea.
struct NightAttempt: Codable, Equatable, Hashable, Identifiable, Sendable {
    let index: Int
    let agent: AgentKind
    let title: String
    let ideaId: String?
    let ideaNumber: Int?
    let session: String?
    let branch: String?
    /// waiting, running, done, stopped, skipped or failed.
    let state: String
    let startedMs: Int64?
    let finishedMs: Int64?
    let minutes: Int
    /// 0…1: time used of the attempt's budget (1 when it ended).
    let progress: Double
    let note: String?
    /// lead or dead_end, once it ended.
    let outcome: String?

    var id: Int { index }
    var isRunning: Bool { state == "running" }
    var isWaiting: Bool { state == "waiting" }
    var isLead: Bool { outcome == "lead" }
    var outcomeLabel: String? {
        switch outcome {
        case "lead": "lead"
        case "dead_end": "dead end"
        default: nil
        }
    }

    init(
        index: Int, agent: AgentKind, title: String, ideaId: String? = nil, ideaNumber: Int? = nil,
        session: String? = nil, branch: String? = nil, state: String = "waiting",
        startedMs: Int64? = nil, finishedMs: Int64? = nil, minutes: Int = 60, progress: Double = 0,
        note: String? = nil, outcome: String? = nil
    ) {
        self.index = index; self.agent = agent; self.title = title
        self.ideaId = ideaId; self.ideaNumber = ideaNumber; self.session = session
        self.branch = branch; self.state = state; self.startedMs = startedMs
        self.finishedMs = finishedMs; self.minutes = minutes; self.progress = progress
        self.note = note; self.outcome = outcome
    }

    enum CodingKeys: String, CodingKey {
        case index, agent, title, ideaId, ideaNumber, session, branch, state
        case startedMs, finishedMs, minutes, progress, note, outcome
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        index = try c.decodeIfPresent(Int.self, forKey: .index) ?? 0
        agent = try c.decodeIfPresent(AgentKind.self, forKey: .agent) ?? .unknown
        title = try c.decodeIfPresent(String.self, forKey: .title) ?? ""
        ideaId = try c.decodeIfPresent(String.self, forKey: .ideaId)
        ideaNumber = try c.decodeIfPresent(Int.self, forKey: .ideaNumber)
        session = try c.decodeIfPresent(String.self, forKey: .session)
        branch = try c.decodeIfPresent(String.self, forKey: .branch)
        state = try c.decodeIfPresent(String.self, forKey: .state) ?? "waiting"
        startedMs = try c.decodeIfPresent(Int64.self, forKey: .startedMs)
        finishedMs = try c.decodeIfPresent(Int64.self, forKey: .finishedMs)
        minutes = try c.decodeIfPresent(Int.self, forKey: .minutes) ?? 0
        progress = try c.decodeIfPresent(Double.self, forKey: .progress) ?? 0
        note = try c.decodeIfPresent(String.self, forKey: .note)
        outcome = try c.decodeIfPresent(String.self, forKey: .outcome)
    }
}

/// A number the plan's eval printed: exploratory, never a verdict.
struct NightEvalNumber: Codable, Equatable, Hashable, Identifiable, Sendable {
    let name: String
    let value: Double
    let base: Double?

    var id: String { name }
}

struct NightLead: Codable, Equatable, Hashable, Identifiable, Sendable {
    let title: String
    let evidence: String
    let resultIds: [String]
    let branch: String?
    let attempt: Int
    let agent: AgentKind?
    let session: String?
    let commits: Int
    /// passed, failed, … (the project's checks on the branch).
    let checksState: String?
    let checks: String?
    let eval: [NightEvalNumber]
    /// The attempt's own log (Markdown).
    let log: String?
    let ideaId: String?
    /// applied, kept or discarded once acted on.
    let review: String?

    var id: String { "\(attempt)|\(title)" }

    enum CodingKeys: String, CodingKey {
        case title, evidence, resultIds, branch, attempt, agent, session, commits
        case checksState, checks, eval, log, ideaId, review
    }

    init(
        title: String, evidence: String, resultIds: [String] = [], branch: String? = nil,
        attempt: Int = 0, agent: AgentKind? = nil, session: String? = nil, commits: Int = 0,
        checksState: String? = nil, checks: String? = nil, eval: [NightEvalNumber] = [],
        log: String? = nil, ideaId: String? = nil, review: String? = nil
    ) {
        self.title = title; self.evidence = evidence; self.resultIds = resultIds
        self.branch = branch; self.attempt = attempt; self.agent = agent
        self.session = session; self.commits = commits; self.checksState = checksState
        self.checks = checks; self.eval = eval; self.log = log; self.ideaId = ideaId
        self.review = review
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        title = try c.decode(String.self, forKey: .title)
        evidence = try c.decodeIfPresent(String.self, forKey: .evidence) ?? ""
        resultIds = try c.decodeIfPresent([String].self, forKey: .resultIds) ?? []
        branch = try c.decodeIfPresent(String.self, forKey: .branch)
        attempt = try c.decodeIfPresent(Int.self, forKey: .attempt) ?? 0
        agent = try c.decodeIfPresent(AgentKind.self, forKey: .agent)
        session = try c.decodeIfPresent(String.self, forKey: .session)
        commits = try c.decodeIfPresent(Int.self, forKey: .commits) ?? 0
        checksState = try c.decodeIfPresent(String.self, forKey: .checksState)
        checks = try c.decodeIfPresent(String.self, forKey: .checks)
        eval = try c.decodeIfPresent([NightEvalNumber].self, forKey: .eval) ?? []
        log = try c.decodeIfPresent(String.self, forKey: .log)
        ideaId = try c.decodeIfPresent(String.self, forKey: .ideaId)
        review = try c.decodeIfPresent(String.self, forKey: .review)
    }
}

struct NightDeadEnd: Codable, Equatable, Hashable, Identifiable, Sendable {
    let title: String
    let why: String
    let attempt: Int
    let agent: AgentKind?
    let branch: String?
    let log: String?
    let ideaId: String?
    let review: String?

    var id: String { "\(attempt)|\(title)" }

    enum CodingKeys: String, CodingKey {
        case title, why, attempt, agent, branch, log, ideaId, review
    }

    init(
        title: String, why: String, attempt: Int = 0, agent: AgentKind? = nil,
        branch: String? = nil, log: String? = nil, ideaId: String? = nil, review: String? = nil
    ) {
        self.title = title; self.why = why; self.attempt = attempt; self.agent = agent
        self.branch = branch; self.log = log; self.ideaId = ideaId; self.review = review
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        title = try c.decode(String.self, forKey: .title)
        why = try c.decodeIfPresent(String.self, forKey: .why) ?? ""
        attempt = try c.decodeIfPresent(Int.self, forKey: .attempt) ?? 0
        agent = try c.decodeIfPresent(AgentKind.self, forKey: .agent)
        branch = try c.decodeIfPresent(String.self, forKey: .branch)
        log = try c.decodeIfPresent(String.self, forKey: .log)
        ideaId = try c.decodeIfPresent(String.self, forKey: .ideaId)
        review = try c.decodeIfPresent(String.self, forKey: .review)
    }
}

/// An action styrd refused for a night's agent while nobody was watching.
struct NightRefusal: Codable, Equatable, Hashable, Identifiable, Sendable {
    let atMs: Int64
    let attempt: Int?
    let agent: AgentKind?
    let action: String
    let why: String

    var id: String { "\(atMs)|\(action)" }
}

struct NightNotebook: Codable, Equatable, Hashable, Sendable {
    let leads: [NightLead]
    let deadEnds: [NightDeadEnd]
    let refused: [NightRefusal]
    /// Actions allowed unattended (counted, not listed).
    let allowed: Int
    /// "Night wide: 3 leads, 5 dead ends".
    let headline: String

    enum CodingKeys: String, CodingKey {
        case leads, deadEnds, refused, allowed, headline
    }

    init(
        leads: [NightLead] = [], deadEnds: [NightDeadEnd] = [], refused: [NightRefusal] = [],
        allowed: Int = 0, headline: String = ""
    ) {
        self.leads = leads
        self.deadEnds = deadEnds
        self.refused = refused
        self.allowed = allowed
        self.headline = headline
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        leads = try c.decodeIfPresent([NightLead].self, forKey: .leads) ?? []
        deadEnds = try c.decodeIfPresent([NightDeadEnd].self, forKey: .deadEnds) ?? []
        refused = try c.decodeIfPresent([NightRefusal].self, forKey: .refused) ?? []
        allowed = try c.decodeIfPresent(Int.self, forKey: .allowed) ?? 0
        headline = try c.decodeIfPresent(String.self, forKey: .headline) ?? ""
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
    let attempts: [NightAttempt]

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
            if let nb = notebook {
                let leads = "\(nb.leads.count) \(nb.leads.count == 1 ? "lead" : "leads")"
                let dead = "\(nb.deadEnds.count) \(nb.deadEnds.count == 1 ? "dead end" : "dead ends")"
                return "\(leads), \(dead) (exploratory)"
            }
            if !attempts.isEmpty, state.isRunning {
                let running = attempts.filter(\.isRunning).count
                return "\(running) of \(attempts.count) attempts running"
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
        case variants, stages, flakyTasks, holdoutTasks, reportResultId, notebook, attempts
    }

    init(
        id: String, name: String, title: String, kind: NightKind, folder: String, machine: String,
        state: NightState, planSha256: String? = nil, lockedMs: Int64? = nil,
        startAtMs: Int64? = nil, stopAtMs: Int64? = nil, startedMs: Int64? = nil, finishedMs: Int64? = nil,
        variants: [NightVariant] = [], stages: [NightStage] = [],
        flakyTasks: Int? = nil, holdoutTasks: Int? = nil,
        reportResultId: String? = nil, notebook: NightNotebook? = nil,
        attempts: [NightAttempt] = []
    ) {
        self.id = id; self.name = name; self.title = title; self.kind = kind
        self.folder = folder; self.machine = machine; self.state = state
        self.planSha256 = planSha256; self.lockedMs = lockedMs
        self.startAtMs = startAtMs; self.stopAtMs = stopAtMs
        self.startedMs = startedMs; self.finishedMs = finishedMs
        self.variants = variants; self.stages = stages
        self.flakyTasks = flakyTasks; self.holdoutTasks = holdoutTasks
        self.reportResultId = reportResultId; self.notebook = notebook
        self.attempts = attempts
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
        attempts = try c.decodeIfPresent([NightAttempt].self, forKey: .attempts) ?? []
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
    let attempts: [NightAttempt]
    let planYaml: String?

    var summary: NightSummary {
        NightSummary(
            id: id, name: name, title: title, kind: kind, folder: folder, machine: machine,
            state: state, planSha256: planSha256, lockedMs: lockedMs,
            startAtMs: startAtMs, stopAtMs: stopAtMs, startedMs: startedMs, finishedMs: finishedMs,
            variants: variants, stages: stages, flakyTasks: flakyTasks, holdoutTasks: holdoutTasks,
            reportResultId: reportResultId, notebook: notebook, attempts: attempts
        )
    }

    var shortFingerprint: String? { summary.shortFingerprint }
    var folderName: String { summary.folderName }
    var winningVariants: [NightVariant] { summary.winningVariants }

    enum CodingKeys: String, CodingKey {
        case id, name, title, kind, folder, machine, state
        case planSha256, lockedMs, startAtMs, stopAtMs, startedMs, finishedMs
        case variants, stages, flakyTasks, holdoutTasks, reportResultId, notebook, attempts, planYaml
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
        self.attempts = summary.attempts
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
        attempts = try c.decodeIfPresent([NightAttempt].self, forKey: .attempts) ?? []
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

/// A draft confirm plan written for a lead ("Confirm tonight"): not locked or started.
struct NightConfirmResponse: Codable, Equatable, Sendable {
    let name: String
    let planYaml: String
    let path: String?
}

/// What applying or discarding a lead did, and the night afterwards.
struct NightLeadResult: Codable, Equatable, Sendable {
    let message: String
    let night: NightDetail
}

enum NightLeadAction: String, Sendable {
    case apply, discard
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
