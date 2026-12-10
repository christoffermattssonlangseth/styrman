import Foundation

enum JobOutcome: String, Codable, Sendable {
    case queued, running, ready, failed, skipped
    case noChange = "no_change"
    case unknown

    init(from decoder: Decoder) throws {
        self = Self(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .unknown
    }

    var label: String {
        switch self {
        case .unknown: "Unknown"
        case .queued: "Queued"
        case .running: "Running"
        case .ready: "Ready"
        case .failed: "Failed"
        case .skipped: "Skipped"
        case .noChange: "No change"
        }
    }
}

struct JobInfo: Decodable, Equatable, Sendable {
    let repo: String
    let repoName: String
    let name: String
    let agent: String
    let prompt: String
    let trigger: String
    let schedule: String?
    let watch: String?
    let minGapMinutes: Int?
    let base: String?
    let budgetMinutes: Int
    let enabled: Bool
    let paused: Bool
    let nextRunMs: Int64?
    let lastOutcome: JobOutcome?
    let lastRunMs: Int64?
    /// Its jobs file is new or changed and nobody accepted it: it doesn't run (older Macs: absent).
    let waitingAcceptance: Bool?

    var isWaitingAcceptance: Bool { waitingAcceptance == true }

    enum CodingKeys: String, CodingKey {
        case repo, name, agent, prompt, trigger, schedule, watch, base, enabled, paused
        case repoName = "repo_name", minGapMinutes = "min_gap_minutes", budgetMinutes = "budget_minutes"
        case nextRunMs = "next_run_ms", lastOutcome = "last_outcome", lastRunMs = "last_run_ms"
        case waitingAcceptance = "waiting_acceptance"
    }

    var triggerLabel: String {
        if let watch { return "When files land in \(watch)" }
        guard let schedule else { return "Schedule unavailable" }
        if schedule == "hourly" { return "Every hour on the hour" }
        let parts = schedule.split(separator: " ")
        guard parts.count == 2 else { return schedule }
        let time = parts[1]
        switch parts[0] {
        case "daily":
            let hour = Int(time.prefix(2))
            return hour.map { $0 < 5 } == true ? "Every night at \(time)" : "Every day at \(time)"
        case "weekdays": return "Weekdays at \(time)"
        case "weekends": return "Weekends at \(time)"
        case "every":
            guard time.hasSuffix("h"), let hours = Int(time.dropLast()) else { return schedule }
            return hours == 1 ? "Every hour on the hour" : "Every \(hours) hours from midnight"
        default:
            let names = ["mon": "Monday", "tue": "Tuesday", "wed": "Wednesday", "thu": "Thursday",
                         "fri": "Friday", "sat": "Saturday", "sun": "Sunday"]
            let days = parts[0].split(separator: ",")
            let labels = days.compactMap { names[String($0)] }
            guard labels.count == days.count, !labels.isEmpty else { return schedule }
            return "\(labels.joined(separator: ", ")) at \(time)"
        }
    }
}

struct JobRun: Codable, Equatable, Sendable, Identifiable {
    enum Review: String, Codable, Sendable {
        case merged, approved, discarded
    }

    struct Checks: Codable, Equatable, Sendable {
        let state: String
        let summary: String
    }

    let id: String
    let repo: String
    let repoName: String
    let job: String
    let agent: String
    let trigger: String
    let outcome: JobOutcome
    let review: Review?
    let needsReview: Bool
    let reason: String?
    let startedMs: Int64
    let finishedMs: Int64?
    let session: String?
    let branch: String?
    let base: String?
    let baseCommit: String?
    let commits: Int
    let filesChanged: Int
    let insertions: Int
    let deletions: Int
    let summary: String?
    let checks: Checks?
    let newFiles: [String]
    /// While it runs: what its agent waits for in its terminal ("Claude asks to trust the folder").
    let waiting: String?

    enum CodingKeys: String, CodingKey {
        case id, repo, job, agent, trigger, outcome, review, reason, session, branch, base, waiting
        case commits, insertions, deletions, summary, checks
        case repoName = "repo_name", needsReview = "needs_review"
        case startedMs = "started_ms", finishedMs = "finished_ms", baseCommit = "base_commit"
        case filesChanged = "files_changed", newFiles = "new_files"
    }

    /// In the Inbox: waiting for review, or its agent waiting for you while it runs.
    var needsYou: Bool { needsReview || (outcome == .running && waiting != nil) }

    var rowTitle: String {
        if outcome == .running, let waiting { return "Job \(job) is waiting: \(waiting)" }
        let status: String
        if let reviewLabel {
            status = reviewLabel
        } else {
            switch outcome {
            case .ready: status = "a change to review"
            case .failed: status = checks.map { $0.state != "passed" } == true ? "failed, checks fail" : "failed"
            default: status = outcome.label.lowercased()
            }
        }
        return "Job \(job): \(status)"
    }

    var reviewLabel: String? {
        switch review {
        case .merged: base.map { "Merged into \($0)" } ?? "Merged"
        case .approved: branch.map { "Branch \($0) is ready to merge" } ?? "Approved"
        case .discarded: "Discarded"
        case nil: nil
        }
    }

    var canShowDiff: Bool {
        branch != nil && baseCommit != nil && review != .discarded && review != .merged
    }
}

/// A jobs file that's new or changed since it was accepted: nothing in it runs until accepted.
struct JobsFilePending: Decodable, Equatable, Sendable, Identifiable {
    struct Change: Decodable, Equatable, Sendable {
        enum Kind: String, Decodable, Sendable {
            case added, removed, changed
        }

        let job: String
        let kind: Kind
        let details: [String]
        /// The prompt's lines, each starting with "  " (same), "- " (gone) or "+ " (new).
        let promptDiff: String?

        enum CodingKeys: String, CodingKey {
            case job, kind, details
            case promptDiff = "prompt_diff"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            job = try c.decode(String.self, forKey: .job)
            kind = try c.decode(Kind.self, forKey: .kind)
            details = try c.decodeIfPresent([String].self, forKey: .details) ?? []
            promptDiff = try c.decodeIfPresent(String.self, forKey: .promptDiff)
        }

        var title: String {
            switch kind {
            case .added: "New job \(job)"
            case .removed: "Job \(job) removed"
            case .changed: "Job \(job) changed"
            }
        }
    }

    let repo: String
    let repoName: String
    let sha256: String
    let first: Bool
    let changes: [Change]

    var id: String { repo }

    var headline: String {
        first ? "New jobs file in \(repoName)" : "Jobs file changed in \(repoName)"
    }

    enum CodingKeys: String, CodingKey {
        case repo, sha256, first, changes
        case repoName = "repo_name"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        repo = try c.decode(String.self, forKey: .repo)
        repoName = try c.decode(String.self, forKey: .repoName)
        sha256 = try c.decode(String.self, forKey: .sha256)
        first = try c.decodeIfPresent(Bool.self, forKey: .first) ?? false
        changes = try c.decodeIfPresent([Change].self, forKey: .changes) ?? []
    }
}

struct JobsSnapshot: Decodable, Sendable {
    struct FileError: Decodable, Sendable {
        let repo: String
        let message: String
    }

    let jobs: [JobInfo]
    let runs: [JobRun]
    let errors: [FileError]
    /// Jobs files waiting to be accepted (older Macs don't send it).
    let pending: [JobsFilePending]

    init(jobs: [JobInfo], runs: [JobRun], errors: [FileError], pending: [JobsFilePending] = []) {
        self.jobs = jobs
        self.runs = runs
        self.errors = errors
        self.pending = pending
    }

    enum CodingKeys: String, CodingKey {
        case jobs, runs, errors, pending
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        jobs = try c.decode([JobInfo].self, forKey: .jobs)
        runs = try c.decode([JobRun].self, forKey: .runs)
        errors = try c.decodeIfPresent([FileError].self, forKey: .errors) ?? []
        pending = try c.decodeIfPresent([JobsFilePending].self, forKey: .pending) ?? []
    }
}

struct JobRunDiff: Decodable, Sendable {
    let run: String
    let branch: String
    let base: String
    let stat: String
    let diff: String
    let truncated: Bool
}
