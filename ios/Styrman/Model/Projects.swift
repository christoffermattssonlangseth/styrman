import Foundation

struct PinnedProject: Decodable, Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let root: String
    let sessionsOpen: UInt32

    private enum CodingKeys: String, CodingKey {
        case id, name, root, sessionsOpen = "sessions_open"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        root = try c.decode(String.self, forKey: .root)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? (root as NSString).lastPathComponent
        sessionsOpen = try c.decodeIfPresent(UInt32.self, forKey: .sessionsOpen) ?? 0
    }
}

struct ProjectFilter {
    static let selectionKey = "selectedProject"
    let projectID: String?

    func includes(_ session: SessionSummary) -> Bool {
        guard let projectID else { return true }
        return session.project == projectID
    }

    func sessions(in sessions: [SessionSummary]) -> [SessionSummary] {
        projectID == nil ? sessions : sessions.filter(includes)
    }

    func waitingElsewhere(in sessions: [SessionSummary]) -> Int {
        guard projectID != nil else { return 0 }
        return sessions.count { $0.shared && $0.status == .needsApproval && !includes($0) }
    }
}

struct MachineProject: Identifiable {
    let project: PinnedProject
    let connection: DaemonConnection

    let id: String

    @MainActor init(project: PinnedProject, connection: DaemonConnection) {
        self.project = project
        self.connection = connection
        id = "\(connection.credentials?.deviceId ?? connection.host)/\(project.id)"
    }

    @MainActor static func on(_ connection: DaemonConnection) -> [MachineProject] {
        guard connection.state == .connected else { return [] }
        return connection.projects.map { MachineProject(project: $0, connection: connection) }
    }
}
