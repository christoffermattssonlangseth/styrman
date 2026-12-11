// Tasks for people over HTTP (see docs/card-deck.md, "Additive HTTP and protocol"):
// the queue, one task, its assets (in memory only, never cached), answers, and
// team claims. Older Macs answer 404 to `GET /v1/tasks`; they keep the card deck list.

import Foundation

extension DaemonConnection {
    func fetchTasks() async throws -> [TaskSummary] {
        let (data, status) = try await httpCall("v1/tasks", timeout: 15, ephemeral: true)
        humanTasksSupported = TasksSupport.after(status: status, was: humanTasksSupported)
        guard status == 200 else { throw Self.taskFailure(status, data) }
        return try TasksJSON.decoder.decode(TaskList.self, from: data).tasks
    }

    func fetchTask(_ id: String) async throws -> TaskDetail {
        let (data, status) = try await httpCall("v1/tasks/\(Self.pathPart(id))", timeout: 15, ephemeral: true)
        guard status == 200 else { throw Self.taskFailure(status, data) }
        let detail = try TasksJSON.decoder.decode(TaskDetail.self, from: data)
        upsertLocalTask(detail.summary)
        return detail
    }

    /// One item's asset (`slot`: swipe image 0 / context 1, pick option index, compare
    /// A 0 / B 1, approve file 0), straight into memory over an ephemeral session.
    func fetchTaskAsset(_ id: String, item n: Int, slot: Int = 0) async throws -> (data: Data, mime: String?) {
        let (data, status, headers) = try await httpResponse(
            "v1/tasks/\(Self.pathPart(id))/items/\(n)/image",
            query: [URLQueryItem(name: "slot", value: String(slot))],
            timeout: 60,
            ephemeral: true
        )
        guard status == 200 else { throw Self.taskFailure(status, data) }
        return (data, headers["content-type"])
    }

    /// Posts one item's answer (`.null` undoes it); returns the task's progress.
    func postTaskAnswer(_ id: String, itemId: String, answer: JSONValue) async throws -> DeckAnswerResponse {
        let body = try TasksJSON.encoder.encode(TaskAnswerRequest(id: itemId, answer: answer))
        let (data, status) = try await httpCall(
            "v1/tasks/\(Self.pathPart(id))/answers",
            method: "POST",
            body: body,
            timeout: 15,
            ephemeral: true
        )
        guard status == 200 else { throw Self.taskFailure(status, data) }
        let progress = try DeckJSON.decoder.decode(DeckAnswerResponse.self, from: data)
        if let idx = humanTasks.firstIndex(where: { $0.id == id }) {
            if humanTasks[idx].answered != progress.answered { humanTasks[idx].answered = progress.answered }
            if humanTasks[idx].total != progress.total { humanTasks[idx].total = progress.total }
            if humanTasks[idx].state != progress.state { humanTasks[idx].state = progress.state }
        }
        return progress
    }

    @discardableResult
    func claimTask(_ id: String) async throws -> InboxClaim {
        let (data, status) = try await httpCall("v1/tasks/\(Self.pathPart(id))/claim", method: "POST", timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        let claim = try ClaimsJSON.decoder.decode(InboxClaim.self, from: data)
        setLocalTaskClaim(id, claim)
        return claim
    }

    func unclaimTask(_ id: String) async throws {
        let (data, status) = try await httpCall("v1/tasks/\(Self.pathPart(id))/unclaim", method: "POST", timeout: 12)
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        setLocalTaskClaim(id, nil)
    }

    @discardableResult
    func handOffTask(_ id: String, toPersonId: String, note: String?) async throws -> InboxClaim {
        let trimmed = note?.trimmingCharacters(in: .whitespacesAndNewlines)
        let body = try TasksJSON.encoder.encode(
            TaskHandoffRequest(toPersonId: toPersonId, note: (trimmed?.isEmpty == false) ? trimmed : nil)
        )
        let (data, status) = try await httpCall(
            "v1/tasks/\(Self.pathPart(id))/handoff", method: "POST", body: body, timeout: 12
        )
        guard status == 200 else { throw TeamAPIError.parse(status: status, data: data) }
        let claim = try ClaimsJSON.decoder.decode(InboxClaim.self, from: data)
        setLocalTaskClaim(id, claim)
        return claim
    }

    /// Silently refreshes `humanTasks` when connected. A Mac without the task queue
    /// (404) is remembered as such, and its decks list as before.
    func refreshHumanTasks() async {
        #if DEBUG
        if isFixture { return }
        #endif
        guard state == .connected, credentials != nil || isDemo else { return }
        do {
            let fresh = try await fetchTasks()
            if fresh != humanTasks { humanTasks = fresh }
        } catch {
            if humanTasksSupported == false { humanTasks = [] }
            // Otherwise a transient failure: keep what we had.
        }
    }

    /// The people a task can be handed to here: members (not viewers) of its
    /// workspace for a team task, otherwise every member; never its current claimant.
    func handoffCandidates(for task: TaskSummary) -> [TeamPerson] {
        let eligible: [TeamPerson]
        if case .team(let workspaceId) = task.route,
           let workspace = teamWorkspaces.first(where: { $0.id == workspaceId }) {
            let members = Set(workspace.people.filter { $0.role.lowercased() != "viewer" }.map(\.id))
            eligible = teamPeople.filter { members.contains($0.id) }
        } else {
            eligible = teamPeople
        }
        return eligible.filter { $0.role.lowercased() != "viewer" && $0.id != task.claim?.claimedBy }
    }

    private func setLocalTaskClaim(_ id: String, _ claim: InboxClaim?) {
        if let idx = humanTasks.firstIndex(where: { $0.id == id }) {
            if humanTasks[idx].claim != claim { humanTasks[idx].claim = claim }
        }
    }

    private func upsertLocalTask(_ summary: TaskSummary) {
        if let idx = humanTasks.firstIndex(where: { $0.id == summary.id }) {
            if humanTasks[idx] != summary { humanTasks[idx] = summary }
        }
    }

    private static func pathPart(_ id: String) -> String {
        id.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed.subtracting(CharacterSet(charactersIn: "/"))) ?? id
    }

    private static func taskFailure(_ status: Int, _ data: Data) -> Error {
        let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
        switch status {
        case 404 where message == nil:
            return QuickAnswer.Failure.status(status, "This Mac doesn't support tasks yet. Update Styrman on the Mac.")
        case 404:
            return QuickAnswer.Failure.status(status, "This task isn't available any more.")
        case 403:
            return QuickAnswer.Failure.status(status, message ?? "You aren't allowed to do that.")
        default:
            return QuickAnswer.Failure.status(status, message ?? "Couldn't load the task (\(status)).")
        }
    }
}
