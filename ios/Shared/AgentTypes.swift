import Foundation

enum AgentKind: String, Codable, Sendable {
    case claude, antigravity, codex, pty
    case unknown

    init(from decoder: Decoder) throws {
        self = AgentKind(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .unknown
    }

    var displayName: String {
        switch self {
        case .claude: "Claude"
        case .antigravity: "agy"
        case .codex: "Codex"
        case .pty: "Shell"
        case .unknown: "Agent"
        }
    }
}

enum SessionStatus: String, Codable, Sendable {
    case working, needsApproval = "needs_approval", waiting, error, done
    case unknown

    init(from decoder: Decoder) throws {
        self = SessionStatus(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .unknown
    }

    var needsUser: Bool { self == .needsApproval || self == .waiting }
}

enum ToolKind: String, Codable, Sendable {
    case read, edit, delete, move, search, execute, think, fetch, mcp, other
    init(from decoder: Decoder) throws {
        self = ToolKind(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .other
    }
}
