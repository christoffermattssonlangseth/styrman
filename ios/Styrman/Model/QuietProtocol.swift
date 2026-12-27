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

/// What a crash of the Mac (or of Styrman) interrupted: the Recovery card, owner only.
/// The Mac only reports; Resume is the owner's tap.
struct RecoveryReport: Decodable, Equatable, Sendable {
    struct Session: Decodable, Equatable, Sendable, Identifiable {
        let session: String
        let agent: AgentKind
        let name: String?
        let status: SessionStatus
        let lead: Bool
        let repo: String?
        let worktree: String?
        let branch: String?
        let uncommitted: Int?
        let lastCommit: String?
        let goal: String?
        let agentGone: Bool
        /// "resume", "handoff" or "nothing".
        let suggestion: String
        let why: String
        var id: String { session }
        var canResume: Bool { agentGone && suggestion == "resume" }

        private enum CodingKeys: String, CodingKey {
            case session, agent, name, status, lead, repo, worktree, branch, uncommitted, goal, suggestion, why
            case lastCommit = "last_commit", agentGone = "agent_gone"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            session = try c.decode(String.self, forKey: .session)
            agent = (try? c.decode(AgentKind.self, forKey: .agent)) ?? .unknown
            name = try? c.decodeIfPresent(String.self, forKey: .name)
            status = (try? c.decode(SessionStatus.self, forKey: .status)) ?? .unknown
            lead = (try? c.decodeIfPresent(Bool.self, forKey: .lead)) ?? false
            repo = try? c.decodeIfPresent(String.self, forKey: .repo)
            worktree = try? c.decodeIfPresent(String.self, forKey: .worktree)
            branch = try? c.decodeIfPresent(String.self, forKey: .branch)
            uncommitted = try? c.decodeIfPresent(Int.self, forKey: .uncommitted)
            lastCommit = try? c.decodeIfPresent(String.self, forKey: .lastCommit)
            goal = try? c.decodeIfPresent(String.self, forKey: .goal)
            agentGone = (try? c.decodeIfPresent(Bool.self, forKey: .agentGone)) ?? true
            suggestion = (try? c.decodeIfPresent(String.self, forKey: .suggestion)) ?? "nothing"
            why = (try? c.decodeIfPresent(String.self, forKey: .why)) ?? ""
        }
    }

    /// A build-queue item marked interrupted (never run again by itself).
    struct Work: Decodable, Equatable, Sendable, Identifiable {
        let id: String
        let label: String
        let command: String?
        /// "running" or "waiting".
        let was: String
    }

    let id: String
    let host: String
    /// "mac_crash", "daemon_crash" or "mac_restart".
    let stop: String
    let lastSeenMs: UInt64
    let atMs: UInt64
    let sessions: [Session]
    let work: [Work]
    let leadTold: String?

    var headline: String {
        switch stop {
        case "mac_crash": "Mac restarted after a crash"
        case "daemon_crash": "Styrman restarted after a crash"
        case "mac_restart": "Mac restarted"
        default: "\(host) restarted"
        }
    }

    private enum CodingKeys: String, CodingKey {
        case id, host, stop, sessions, work
        case lastSeenMs = "last_seen_ms", atMs = "at_ms", leadTold = "lead_told"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        host = (try? c.decodeIfPresent(String.self, forKey: .host)) ?? "Mac"
        stop = (try? c.decodeIfPresent(String.self, forKey: .stop)) ?? ""
        lastSeenMs = (try? c.decodeIfPresent(UInt64.self, forKey: .lastSeenMs)) ?? 0
        atMs = (try? c.decodeIfPresent(UInt64.self, forKey: .atMs)) ?? 0
        sessions = (try? c.decodeIfPresent([Session].self, forKey: .sessions)) ?? []
        work = (try? c.decodeIfPresent([Work].self, forKey: .work)) ?? []
        leadTold = try? c.decodeIfPresent(String.self, forKey: .leadTold)
    }
}
