// The safe screen's data and what it does with it (see `SafeClient` for how it
// reaches the Mac). Deliberately apart from the app's connection, timelines and
// caches. Nothing is stored or queued.

import Foundation
import Observation

struct SafeSnapshot: Decodable, Equatable, Sendable {
    struct Session: Decodable, Equatable, Identifiable, Sendable {
        let id: String
        let agent: String
        let repo: String
        let name: String?
        let status: String
        let acceptsPrompts: Bool
        let requests: [Request]

        enum CodingKeys: String, CodingKey {
            case id, agent, repo, name, status, requests
            case acceptsPrompts = "accepts_prompts"
        }

        var title: String { name.map { "\(repo) · \($0)" } ?? "\(repo) · \(agent)" }

        var statusText: String {
            switch status {
            case "needs_approval": "Needs you"
            case "working": "Working"
            case "waiting": "Your turn"
            case "error": "Error"
            case "done": "Done"
            default: status.replacingOccurrences(of: "_", with: " ").capitalized
            }
        }
    }

    struct Option: Decodable, Equatable, Identifiable, Sendable {
        let id: String
        let kind: String
        let label: String
        var allows: Bool { kind.hasPrefix("allow") }
    }

    struct Request: Decodable, Equatable, Identifiable, Sendable {
        let id: String
        let text: String
        let detail: String?
        let truncated: Bool?
        let options: [Option]
        let questions: [QuickAnswer.Question]?

        /// Nothing that would allow what can't be read here in full.
        var offered: [Option] { truncated == true ? options.filter { !$0.allows } : options }
    }

    let sessions: [Session]
    /// Sessions the Mac left out to keep this small.
    var omitted: Int? = nil
}

/// What is picked and typed for a request's questions.
struct SafeAnswers: Equatable {
    var picked: [Int: Set<Int>] = [:]
    var typed: [Int: String] = [:]

    mutating func toggle(_ question: Int, _ choice: Int, multi: Bool) {
        var now = picked[question] ?? []
        if now.contains(choice) { now.remove(choice) } else if multi { now.insert(choice) } else { now = [choice] }
        picked[question] = now
        if !multi { typed[question] = nil }
    }

    /// The `answer:{…}` option, once every question has one.
    func option(for questions: [QuickAnswer.Question]) -> String? {
        var answers: [String: String] = [:]
        for (i, q) in questions.enumerated() {
            var parts = (picked[i] ?? []).sorted().compactMap {
                q.options.indices.contains($0) ? q.options[$0].label : nil
            }
            let own = (typed[i] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !own.isEmpty { parts = q.multiSelect == true ? parts + [own] : [own] }
            guard !parts.isEmpty else { return nil }
            answers[q.question] = parts.joined(separator: ", ")
        }
        guard !answers.isEmpty,
              let data = try? JSONSerialization.data(withJSONObject: answers, options: [.sortedKeys]),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return "answer:" + json
    }
}

/// What became of an answer sent to a Mac.
enum SafeAnswerResult: Sendable, Equatable {
    case confirmed
    /// The Mac took it; the agent didn't confirm it took effect.
    case unconfirmed
    /// The request closed some other way before the answer took.
    case closed
}

/// Where the safe screen gets and sends things (a fake one in UI tests).
struct SafeBackend: Sendable {
    var machines: @Sendable () -> [Credentials]
    var snapshot: @Sendable (Credentials) async throws -> SafeSnapshot
    var lastReply: @Sendable (Credentials, String) async throws -> String?
    var answer: @Sendable (Credentials, _ session: String, _ request: String, _ option: String) async throws -> Void
    var prompt: @Sendable (Credentials, _ session: String, _ text: String) async throws -> Void
    /// `answer`, saying whether the agent confirmed it (the watch says so); nil: as `answer`.
    var answerConfirmed: (@Sendable (Credentials, _ session: String, _ request: String, _ option: String) async throws
        -> SafeAnswerResult)? = nil

    static let live = over(SafeClient())

    static func over(_ client: SafeClient) -> SafeBackend {
        SafeBackend(
            machines: { CredentialStore.loadAll().machines },
            snapshot: { try await client.snapshot($0) },
            lastReply: { try await client.lastReply($0, session: $1) },
            answer: { try await client.answer($0, session: $1, request: $2, option: $3) },
            prompt: { try await client.prompt($0, session: $1, text: $2) },
            answerConfirmed: { try await client.answerConfirmed($0, session: $1, request: $2, option: $3) })
    }
}

@MainActor
@Observable
final class SafeModel {
    struct Machine: Identifiable {
        let credentials: Credentials
        var sessions: [SafeSnapshot.Session] = []
        var problem: String?
        var loaded = false
        var id: String { credentials.deviceId }
    }

    let backend: SafeBackend
    private(set) var machines: [Machine]
    /// Why the latest answer to a request didn't take, by request.
    private(set) var failures: [String: String] = [:]
    private(set) var sending: Set<String> = []
    private(set) var omitted: [String: Int] = [:]
    /// Kept here, as is each draft, so a Mac that drops out for a moment loses nothing.
    var answers: [String: SafeAnswers] = [:]
    var drafts: [String: String] = [:]
    /// What became of the latest message to each session.
    private(set) var results: [String: String] = [:]
    private(set) var prompting: Set<String> = []

    init(backend: SafeBackend) {
        self.backend = backend
        machines = backend.machines().map { Machine(credentials: $0) }
    }

    /// Every machine at once, so one that can't be reached doesn't hold the others.
    func refresh() async {
        let backend = backend
        await withTaskGroup(of: (String, Result<SafeSnapshot, any Error>).self) { group in
            for m in machines {
                let c = m.credentials
                group.addTask {
                    do { return (c.deviceId, .success(try await backend.snapshot(c))) }
                    catch { return (c.deviceId, .failure(error)) }
                }
            }
            for await (id, result) in group {
                guard !Task.isCancelled, let i = machines.firstIndex(where: { $0.id == id }) else { continue }
                machines[i].loaded = true
                switch result {
                case .success(let snapshot):
                    machines[i].sessions = snapshot.sessions
                    omitted[id] = snapshot.omitted.flatMap { $0 > 0 ? $0 : nil }
                    machines[i].problem = nil
                case .failure(let error):
                    // No stale approvals: what can't be reached isn't offered.
                    machines[i].sessions = []
                    machines[i].problem = "Can't reach \(machines[i].credentials.host). \(error.localizedDescription)"
                }
            }
        }
    }

    func send(_ c: Credentials, session: String) async {
        let submitted = drafts[session] ?? ""
        guard !prompting.contains(session),
              !submitted.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        prompting.insert(session)
        defer { prompting.remove(session) }
        results[session] = nil
        do {
            try await backend.prompt(c, session, submitted)
            // Only what was sent: something typed meanwhile stays.
            if drafts[session] == submitted { drafts[session] = nil }
            results[session] = "Sent ✓"
        } catch {
            // The text stays in the box to try again.
            results[session] = "Not sent: \(error.localizedDescription)"
        }
    }

    func session(_ id: String, on c: Credentials) -> SafeSnapshot.Session? {
        machines.first { $0.id == c.deviceId }?.sessions.first { $0.id == id }
    }

    func answer(_ c: Credentials, session: String, request: String, option: String) async {
        guard !sending.contains(request) else { return }
        sending.insert(request)
        defer { sending.remove(request) }
        failures[request] = nil
        do {
            try await backend.answer(c, session, request, option)
        } catch {
            failures[request] = "Not sent: \(error.localizedDescription)"
        }
        await refresh()
    }
}
