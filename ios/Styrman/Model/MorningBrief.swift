// The morning brief: what the agents did since you last looked, what waits for
// you, what broke (styr-core's `morning::MorningBrief`, snake_case JSON).
// Not the crew's goal brief (`Brief`).

import Foundation

struct MorningBrief: Codable, Equatable, Sendable {
    let sinceMs: Int64
    let untilMs: Int64
    let worked: [Work]
    let waiting: [Waiting]
    let broke: [Broke]
    let jobs: [JobRun]
    /// Night runs that finished in the window (their notebook or report).
    let nights: [Night]
    /// Open tasks for people in your queue, in due order (newer Macs; decoded only).
    var tasks: [TaskSummary] = []
    /// Unread mail that needs the owner's attention, in daemon order.
    var mail: [MailNeed] = []
    /// Night shift goals that ran or are running (newer Macs; decoded only).
    var shift: [ShiftGoal] = []

    struct ShiftGoal: Codable, Equatable, Sendable, Identifiable {
        let id: String
        let goal: String
        /// "running", "done", "failed" or "stopped"
        let state: String
        let report: String?
        let finishedMs: Int64?

        enum CodingKeys: String, CodingKey {
            case id, goal, state, report
            case finishedMs = "finished_ms"
        }

        var symbol: String {
            switch state {
            case "done": "checkmark.circle"
            case "running": "moon.stars"
            case "stopped": "stop.circle"
            default: "xmark.octagon"
            }
        }
    }

    struct Night: Codable, Equatable, Sendable, Identifiable {
        let id: String
        let name: String
        let title: String
        let kind: String
        let state: String
        /// "Night wide: 3 leads, 5 dead ends"
        let headline: String
        let resultId: String?
        let finishedMs: Int64

        enum CodingKeys: String, CodingKey {
            case id, name, title, kind, state, headline
            case resultId = "result_id"
            case finishedMs = "finished_ms"
        }
    }

    struct Work: Codable, Equatable, Sendable, Identifiable {
        let session: String
        let agent: String
        let folder: String?
        let title: String?
        let turns: Int
        let outcome: String?
        let files: [String]
        let running: Bool
        let lastMs: Int64

        var id: String { session }

        enum CodingKeys: String, CodingKey {
            case session, agent, folder, title, turns, outcome, files, running
            case lastMs = "last_ms"
        }

        init(session: String, agent: String, folder: String?, title: String?, turns: Int,
             outcome: String?, files: [String], running: Bool, lastMs: Int64) {
            self.session = session
            self.agent = agent
            self.folder = folder
            self.title = title
            self.turns = turns
            self.outcome = outcome
            self.files = files
            self.running = running
            self.lastMs = lastMs
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            session = try c.decode(String.self, forKey: .session)
            agent = try c.decode(String.self, forKey: .agent)
            folder = try c.decodeIfPresent(String.self, forKey: .folder)
            title = try c.decodeIfPresent(String.self, forKey: .title)
            turns = try c.decodeIfPresent(Int.self, forKey: .turns) ?? 0
            outcome = try c.decodeIfPresent(String.self, forKey: .outcome)
            files = try c.decodeIfPresent([String].self, forKey: .files) ?? []
            running = try c.decodeIfPresent(Bool.self, forKey: .running) ?? false
            lastMs = try c.decodeIfPresent(Int64.self, forKey: .lastMs) ?? 0
        }

        /// "3 turns · 2 files · running"
        var summary: String {
            var parts = [turns == 1 ? "1 turn" : "\(turns) turns"]
            if !files.isEmpty { parts.append(files.count == 1 ? "1 file" : "\(files.count) files") }
            parts.append(running ? "running" : "ended")
            return parts.joined(separator: " · ")
        }
    }

    struct Waiting: Codable, Equatable, Sendable, Identifiable {
        let kind: String
        let session: String?
        let deck: String?
        let title: String
        let detail: String?
        let sinceMs: Int64

        var id: String { "\(kind)-\(session ?? deck ?? title)-\(sinceMs)" }

        enum CodingKeys: String, CodingKey {
            case kind, session, deck, title, detail
            case sinceMs = "since_ms"
        }

        var symbol: String {
            switch kind {
            case "question": "questionmark.bubble"
            case "deck": "rectangle.stack"
            default: "hand.raised"
            }
        }
    }

    struct Broke: Codable, Equatable, Sendable, Identifiable {
        let kind: String
        let session: String?
        let title: String
        let detail: String?
        let atMs: Int64

        var id: String { "\(kind)-\(session ?? "")-\(title)-\(atMs)-\(detail ?? "")" }

        enum CodingKeys: String, CodingKey {
            case kind, session, title, detail
            case atMs = "at_ms"
        }

        var symbol: String {
            switch kind {
            case "session_died": "bolt.slash"
            case "agent_check": "arrow.triangle.2.circlepath"
            case "checks_fail": "checklist.unchecked"
            case "warning": "exclamationmark.triangle"
            default: "xmark.octagon"
            }
        }
    }

    enum CodingKeys: String, CodingKey {
        case worked, waiting, broke, jobs, nights
        case sinceMs = "since_ms"
        case untilMs = "until_ms"
    }

    init(
        sinceMs: Int64, untilMs: Int64, worked: [Work], waiting: [Waiting], broke: [Broke],
        jobs: [JobRun] = [], nights: [Night] = []
    ) {
        self.sinceMs = sinceMs
        self.untilMs = untilMs
        self.worked = worked
        self.waiting = waiting
        self.broke = broke
        self.jobs = jobs
        self.nights = nights
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        sinceMs = try c.decode(Int64.self, forKey: .sinceMs)
        untilMs = try c.decodeIfPresent(Int64.self, forKey: .untilMs) ?? sinceMs
        worked = try c.decodeIfPresent(Lossy<Work>.self, forKey: .worked)?.values ?? []
        waiting = try c.decodeIfPresent(Lossy<Waiting>.self, forKey: .waiting)?.values ?? []
        broke = try c.decodeIfPresent(Lossy<Broke>.self, forKey: .broke)?.values ?? []
        jobs = try c.decodeIfPresent(Lossy<JobRun>.self, forKey: .jobs)?.values ?? []
        nights = try c.decodeIfPresent(Lossy<Night>.self, forKey: .nights)?.values ?? []
        let extra = try decoder.container(keyedBy: ExtraKeys.self)
        tasks = (try? extra.decodeIfPresent(Lossy<TaskSummary>.self, forKey: .tasks))?.values ?? []
        mail = (try? extra.decodeIfPresent(Lossy<MailNeed>.self, forKey: .mail))?.values ?? []
        shift = (try? extra.decodeIfPresent(Lossy<ShiftGoal>.self, forKey: .shift))?.values ?? []
    }

    /// Decoded but not encoded (the app never sends a brief).
    private enum ExtraKeys: String, CodingKey { case tasks, mail, shift }

    var isEmpty: Bool {
        worked.isEmpty && waiting.isEmpty && broke.isEmpty && jobs.isEmpty
            && nights.isEmpty && tasks.isEmpty && mail.isEmpty && shift.isEmpty
    }

    /// "Night shift: 1 done, 1 failed", as the push says it.
    var shiftHeadline: String? {
        let parts = ["done", "failed", "stopped", "running"].compactMap { state -> String? in
            let n = shift.filter { $0.state == state }.count
            return n > 0 ? "\(n) \(state)" : nil
        }
        return parts.isEmpty ? nil : "Night shift: \(parts.joined(separator: ", "))"
    }

    /// "4 sessions worked, 2 waiting for you, 1 broke", as the push says it.
    static func headline(worked: Int, waiting: Int, broke: Int) -> String {
        var parts: [String] = []
        if worked > 0 { parts.append(worked == 1 ? "1 session worked" : "\(worked) sessions worked") }
        if waiting > 0 { parts.append("\(waiting) waiting for you") }
        if broke > 0 { parts.append("\(broke) broke") }
        return parts.isEmpty ? "All quiet" : parts.joined(separator: ", ")
    }

    var jobsHeadline: String? {
        guard !jobs.isEmpty else { return nil }
        let ready = jobs.filter { $0.outcome == .ready && $0.needsReview }.count
        let failed = jobs.filter { $0.outcome == .failed }.count
        let count = jobs.count == 1 ? "1 job ran" : "\(jobs.count) jobs ran"
        var details: [String] = []
        if ready > 0 { details.append(ready == 1 ? "1 change to review" : "\(ready) changes to review") }
        if failed > 0 { details.append("\(failed) failed") }
        return details.isEmpty ? count : "\(count): \(details.joined(separator: ", "))"
    }

    var headline: String {
        let activity = Self.headline(worked: worked.count, waiting: waiting.count, broke: broke.count)
        var extra = ([jobsHeadline] + nights.map(\.headline) + [shiftHeadline]).compactMap { $0 }
        if !mail.isEmpty {
            extra.append(mail.count == 1 ? "1 email needs you" : "\(mail.count) emails need you")
        }
        guard !extra.isEmpty else { return activity }
        let more = extra.joined(separator: " · ")
        return activity == "All quiet" ? more : "\(activity) · \(more)"
    }

    /// "the last 16 hours", "the last 25 minutes"
    static func span(ms: Int64) -> String {
        let minutes = max(1, Int(ms / 60_000))
        if minutes < 90 { return minutes == 1 ? "the last minute" : "the last \(minutes) minutes" }
        let hours = Int((Double(ms) / 3_600_000).rounded())
        if hours < 48 { return "the last \(hours) hours" }
        return "the last \(hours / 24) days"
    }
}

struct MailNeed: Codable, Equatable, Sendable {
    let account: String
    let fromName: String
    let fromAddress: String
    let subject: String
    let receivedMs: Int64
    let id: String

    enum CodingKeys: String, CodingKey {
        case account, subject, id
        case fromName = "from_name"
        case fromAddress = "from_address"
        case receivedMs = "received_ms"
    }

    var sender: String { fromName.isEmpty ? fromAddress : fromName }

    var mailbox: String {
        guard let separator = account.firstIndex(of: ":") else { return account }
        return String(account[account.index(after: separator)...])
    }

    var gmailURL: URL? {
        guard account.hasPrefix("gmail:"), !mailbox.isEmpty, !id.isEmpty else { return nil }
        let unreserved = CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~")
        guard let address = mailbox.addingPercentEncoding(withAllowedCharacters: unreserved),
              let messageID = id.addingPercentEncoding(withAllowedCharacters: unreserved) else { return nil }
        return URL(string: "https://mail.google.com/mail/u/?authuser=\(address)#all/\(messageID)")
    }
}
