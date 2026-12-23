import Foundation

/// "Your Mac went quiet": the agents that were working when a Mac stopped answering.
struct QuietReport: Decodable, Equatable, Sendable {
    struct Agent: Decodable, Equatable, Sendable, Identifiable {
        let session: String
        let agent: AgentKind
        let repo: String
        let title: String?
        /// "resumed" or "died".
        let outcome: String
        var id: String { session }
        var resumed: Bool { outcome == "resumed" }
    }

    let id: String
    let host: String
    let quietSinceMs: UInt64
    let backMs: UInt64
    let agents: [Agent]

    private enum CodingKeys: String, CodingKey {
        case id, host, agents, quietSinceMs = "quiet_since_ms", backMs = "back_ms"
    }
}

/// A Mac's part in Macs watching each other.
struct MacWatchInfo: Equatable, Sendable {
    let id: String
    /// It has a way to push, so it can watch.
    let canPush: Bool
    /// Macs whose heartbeats it accepts.
    let watches: [String]
    /// Macs it reports to.
    let watchers: [String]
}

/// Passed from the watching Mac to the watched one, unchanged.
struct MacWatchGrant: Codable, Equatable, Sendable {
    let watcher: String
    let watched: String
    let token: String
    let urls: [String]
}
