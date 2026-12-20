import Foundation

enum UsageStartChoice: String, Codable, Hashable, Sendable {
    case wait, substitute, cancel
}

struct UsageStart: Decodable, Identifiable, Sendable {
    enum State: String, Decodable, Sendable {
        case asking, waiting, ready, launching, started, canceled, failed

        var pending: Bool { self == .asking || self == .waiting || self == .ready }
    }

    let id: String
    let title: String
    let agent: String
    let substitute: String?
    let resetMs: Int64?
    let deadlineMs: Int64?
    let state: State
    let suggested: UsageStartChoice
    let reason: String
    let awaitingGoalApproval: Bool?
    let note: String?
    let session: String?

    private enum CodingKeys: String, CodingKey {
        case id, title, agent, substitute, state, suggested, reason, note, session
        case resetMs = "reset_ms", deadlineMs = "deadline_ms"
        case awaitingGoalApproval = "awaiting_goal_approval"
    }

    static func label(_ name: String) -> String {
        switch name {
        case "claude": "Claude"
        case "codex": "Codex"
        case "antigravity": "agy"
        default: name
        }
    }

    var resetTime: String? {
        resetMs.map { Date(timeIntervalSince1970: Double($0) / 1000).formatted(date: .omitted, time: .shortened) }
    }

    var status: String {
        switch state {
        case .asking: "Waiting for a decision"
        case .waiting where awaitingGoalApproval == true: "Waiting for approval on the phone"
        case .waiting: "Queued for \(Self.label(agent)) at \(resetTime ?? "reset")"
        case .ready, .launching: "Starting"
        case .started: "Started"
        case .canceled: "Canceled"
        case .failed: "Failed to start"
        }
    }

    func title(for choice: UsageStartChoice) -> String? {
        switch choice {
        case .wait: resetTime.map { "Wait for \(Self.label(agent)) (resets \($0))" }
        case .substitute: substitute.map { "Use \(Self.label($0)) now" }
        case .cancel: "Cancel"
        }
    }
}

enum UsageStartAPI {
    static func request(_ creds: Credentials, id: String, choice: UsageStartChoice? = nil) async throws -> UsageStart {
        var request = URLRequest(url: creds.httpBase.appending(path: "v1/usage/starts").appending(path: id))
        request.timeoutInterval = 5
        request.setValue("Bearer \(creds.token)", forHTTPHeaderField: "Authorization")
        if let choice {
            request.httpMethod = "POST"
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONEncoder().encode(choice)
        }
        let (data, response) = try await URLSession.shared.data(for: request)
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        return try JSONDecoder().decode(UsageStart.self, from: data)
    }

    static func machine(for id: String, named: String? = nil) async -> (Credentials, UsageStart)? {
        let machines = CredentialStore.loadAll().machines.filter { named == nil || $0.deviceId == named }
        return await withTaskGroup(of: (Credentials, UsageStart)?.self) { group in
            for creds in machines {
                group.addTask {
                    guard let start = try? await request(creds, id: id) else { return nil }
                    return (creds, start)
                }
            }
            for await match in group {
                if let match { group.cancelAll(); return match }
            }
            return nil
        }
    }
}
