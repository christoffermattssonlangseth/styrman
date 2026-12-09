import Foundation

enum JobOutcome: String, Codable, Sendable {
    case running, ready, failed, skipped
    case noChange = "no_change"

    var label: String {
        switch self {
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

    enum CodingKeys: String, CodingKey {
        case repo, name, agent, prompt, trigger, schedule, watch, base, enabled, paused
        case repoName = "repo_name", minGapMinutes = "min_gap_minutes", budgetMinutes = "budget_minutes"
        case nextRunMs = "next_run_ms", lastOutcome = "last_outcome", lastRunMs = "last_run_ms"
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

    enum CodingKeys: String, CodingKey {
        case id, repo, job, agent, trigger, outcome, review, reason, session, branch, base
        case commits, insertions, deletions, summary, checks
        case repoName = "repo_name", needsReview = "needs_review"
        case startedMs = "started_ms", finishedMs = "finished_ms", baseCommit = "base_commit"
        case filesChanged = "files_changed", newFiles = "new_files"
    }

    var rowTitle: String {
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

struct JobsSnapshot: Decodable, Sendable {
    struct FileError: Decodable, Sendable {
        let repo: String
        let message: String
    }

    let jobs: [JobInfo]
    let runs: [JobRun]
    let errors: [FileError]
}

struct JobRunDiff: Decodable, Sendable {
    let run: String
    let branch: String
    let base: String
    let stat: String
    let diff: String
    let truncated: Bool
}
