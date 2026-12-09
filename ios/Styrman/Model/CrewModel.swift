// Crew graph model: builds the per-session crew strip (lead in the middle,
// helpers around it, askedBy on a dashed line) and the cross-machine Fleet
// graph from existing session and timeline data.

import Foundation

enum CrewEdgeKind: Equatable, Sendable {
    case helper
    case askedBy
}

/// Direction of an animated message dot along an edge between two agents.
enum CrewTraffic: Equatable, Sendable {
    case none
    /// `styr ask` message sent from lead/asker to helper.
    case outbound
    /// Reply returning from helper back to lead/asker.
    case inbound
}

enum CrewRole: Equatable, Sendable {
    case lead
    case helper
    case askedBy
}

struct CrewMember: Identifiable, Equatable {
    let session: SessionSummary
    let role: CrewRole
    let isCurrent: Bool
    let traffic: CrewTraffic

    var id: String { session.id }
    var isWaitingForUser: Bool { session.status == .needsApproval }
    var isWorking: Bool { session.status == .working }
    var isDone: Bool { session.status == .done }

    var shortLabel: String {
        if let name = session.name, !name.isEmpty { return name }
        return session.agent.displayName
    }
}

/// Layout data for the compact CrewStripView at the top of a session.
struct CrewGraph: Equatable {
    let lead: CrewMember
    let helpers: [CrewMember]
    let askedBy: CrewMember?

    /// The most helpers the strip draws; the rest are a "+N" at the end, so a big
    /// crew never makes the strip wider than a phone.
    static let maxShownHelpers = 6

    /// The helpers the strip draws, in their usual order: anyone waiting for you
    /// first, then those working, then the rest; finished ones are left out first.
    var shownHelpers: [CrewMember] {
        let limit = askedBy == nil ? Self.maxShownHelpers : Self.maxShownHelpers - 1
        guard helpers.count > limit else { return helpers }
        let rank: (CrewMember) -> Int = { $0.isWaitingForUser ? 0 : $0.isWorking ? 1 : $0.isDone ? 3 : 2 }
        let keep = Set(
            helpers.enumerated()
                .sorted { (rank($0.element), $0.offset) < (rank($1.element), $1.offset) }
                .prefix(limit)
                .map(\.offset)
        )
        return helpers.enumerated().filter { keep.contains($0.offset) }.map(\.element)
    }

    /// Helpers not drawn in the strip.
    var hiddenHelperCount: Int { helpers.count - shownHelpers.count }

    /// Shown helpers split evenly on either side of the centred lead avatar.
    var leftHelpers: [CrewMember] {
        let shown = shownHelpers
        return Array(shown.prefix(shown.count / 2))
    }

    var rightHelpers: [CrewMember] {
        let shown = shownHelpers
        return Array(shown.dropFirst(shown.count / 2))
    }

    /// Where a member sits in the strip, left to right: the asker, the left helpers,
    /// the lead, the right helpers. Nil for one not drawn (past the "+n").
    func position(of id: String) -> Int? {
        let row = (askedBy.map { [$0] } ?? []) + leftHelpers + [lead] + rightHelpers
        return row.firstIndex { $0.id == id }
    }

    /// True when the session belongs to a crew (has helpers or an `askedBy` peer).
    var shouldShowStrip: Bool {
        !helpers.isEmpty || askedBy != nil
    }

    /// True if any member in this crew is waiting on the user.
    var hasWaitingMember: Bool {
        lead.isWaitingForUser || helpers.contains(where: \.isWaitingForUser) || (askedBy?.isWaitingForUser == true)
    }

    /// Builds a crew graph for `sessionId` using only existing session + timeline data.
    @MainActor
    static func build(
        for sessionId: String,
        in sessions: [SessionSummary],
        timelineFor: (String) -> SessionTimeline?,
        nowMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)
    ) -> CrewGraph? {
        guard let current = sessions.first(where: { $0.id == sessionId }) else { return nil }

        // Walk up `helperOf` to find the lead of this family.
        var leadSession = current
        var visited: Set<String> = [current.id]
        while let parentId = leadSession.helperOf,
              visited.insert(parentId).inserted,
              let parent = sessions.first(where: { $0.id == parentId }) {
            leadSession = parent
        }

        let helperSessions = sessions
            .filter { $0.helperOf == leadSession.id && $0.id != leadSession.id }
            .sorted { a, b in
                if a.createdMs != b.createdMs { return a.createdMs < b.createdMs }
                return a.id < b.id
            }

        // Cross-project asker (`askedBy`) on either the current session or its lead.
        let askedById = current.askedBy ?? leadSession.askedBy
        let askedBySession = askedById.flatMap { aid in
            sessions.first { $0.id == aid && $0.id != leadSession.id && !helperSessions.contains(where: { $0.id == aid }) }
        }

        let leadMember = CrewMember(
            session: leadSession,
            role: .lead,
            isCurrent: leadSession.id == sessionId,
            traffic: .none
        )

        let helperMembers = helperSessions.map { h in
            CrewMember(
                session: h,
                role: .helper,
                isCurrent: h.id == sessionId,
                traffic: detectTraffic(helper: h, lead: leadSession, helperTimeline: timelineFor(h.id), nowMs: nowMs)
            )
        }

        let askedByMember = askedBySession.map { a in
            CrewMember(
                session: a,
                role: .askedBy,
                isCurrent: a.id == sessionId,
                traffic: detectTraffic(helper: leadSession, lead: a, helperTimeline: timelineFor(leadSession.id), nowMs: nowMs)
            )
        }

        return CrewGraph(lead: leadMember, helpers: helperMembers, askedBy: askedByMember)
    }

    /// Infers whether a `styr ask` message or its reply is actively moving between
    /// `lead` and `helper` based on `AgentMessage` timeline items and status.
    @MainActor
    static func detectTraffic(
        helper: SessionSummary,
        lead: SessionSummary,
        helperTimeline: SessionTimeline?,
        nowMs: Int64
    ) -> CrewTraffic {
        if helper.status == .done { return .none }

        // Check timeline for "Message from …, sent through Styrman:" user turns and subsequent replies.
        if let items = helperTimeline?.items, !items.isEmpty {
            var lastAskIndex: Int?
            var lastReplyAfterAskIndex: Int?
            for (idx, item) in items.enumerated() {
                switch item {
                case .user(_, let text, _, _):
                    if AgentMessage(text) != nil {
                        lastAskIndex = idx
                        lastReplyAfterAskIndex = nil
                    }
                case .assistant:
                    if lastAskIndex != nil {
                        lastReplyAfterAskIndex = idx
                    }
                default:
                    break
                }
            }

            if lastAskIndex != nil {
                if helper.status == .working && lastReplyAfterAskIndex == nil {
                    return .outbound
                }
                if lastReplyAfterAskIndex != nil {
                    // Reply recently came back (within 10 minutes or while lead is still working).
                    let recentReply = (nowMs - helper.updatedMs) < 600_000
                    if recentReply || lead.status == .working {
                        return .inbound
                    }
                }
            }
        }

        // Fallback when helper timeline hasn't been opened yet: working helper implies an active ask.
        if helper.status == .working {
            return .outbound
        }
        if helper.status == .waiting, lead.status == .working, (nowMs - helper.updatedMs) < 300_000 {
            return .inbound
        }
        return .none
    }
}

// MARK: - Fleet Graph Model (Mac & iPad)

struct FleetFamily: Identifiable, Equatable {
    let lead: CrewMember
    let helpers: [CrewMember]
    let askedBy: CrewMember?

    var id: String { lead.id }

    /// Priority for sorting: waiting-for-you (needsApproval) first, then working,
    /// then waiting/error, and finished work settled at the end.
    var sortRank: Int {
        if hasWaitingForUser { return 0 }
        if hasWorking { return 1 }
        if !isAllDone { return 2 }
        return 3
    }

    var hasWaitingForUser: Bool {
        lead.isWaitingForUser || helpers.contains(where: \.isWaitingForUser)
    }

    var hasWorking: Bool {
        lead.isWorking || helpers.contains(where: \.isWorking)
    }

    var isAllDone: Bool {
        lead.isDone && helpers.allSatisfy(\.isDone)
    }

    var latestUpdatedMs: Int64 {
        let helperMax = helpers.map(\.session.updatedMs).max() ?? 0
        return max(lead.session.updatedMs, helperMax)
    }
}

struct FleetMachine: Identifiable {
    let id: String
    let host: String
    let isConnected: Bool
    let families: [FleetFamily]
    let connection: DaemonConnection

    var waitingCount: Int {
        families.reduce(0) { acc, f in
            acc + (f.lead.isWaitingForUser ? 1 : 0) + f.helpers.filter(\.isWaitingForUser).count
        }
    }

    var workingCount: Int {
        families.reduce(0) { acc, f in
            acc + (f.lead.isWorking ? 1 : 0) + f.helpers.filter(\.isWorking).count
        }
    }

    var totalAgentCount: Int {
        families.reduce(0) { $0 + 1 + $1.helpers.count }
    }
}

enum FleetModel {
    /// Builds the live Fleet graph across all paired machines.
    /// Waiting-for-you sessions sort to the front; finished work settles at the end.
    @MainActor
    static func build(
        connections: [DaemonConnection],
        nowMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)
    ) -> [FleetMachine] {
        connections.enumerated().map { idx, conn in
            let sessions = conn.sessions
            let byId = Dictionary(uniqueKeysWithValues: sessions.map { ($0.id, $0) })

            // Top-level leads: sessions without a parent present in this machine's list.
            let leads = sessions.filter { s in
                guard let parent = s.helperOf else { return true }
                return byId[parent] == nil
            }

            let families: [FleetFamily] = leads.map { lead in
                let helperSessions = sessions
                    .filter { $0.helperOf == lead.id && $0.id != lead.id }
                    .sorted { a, b in
                        if a.status == .needsApproval, b.status != .needsApproval { return true }
                        if b.status == .needsApproval, a.status != .needsApproval { return false }
                        if a.createdMs != b.createdMs { return a.createdMs < b.createdMs }
                        return a.id < b.id
                    }

                let helperMembers = helperSessions.map { h in
                    CrewMember(
                        session: h,
                        role: .helper,
                        isCurrent: false,
                        traffic: CrewGraph.detectTraffic(
                            helper: h,
                            lead: lead,
                            helperTimeline: conn.timeline(for: h.id),
                            nowMs: nowMs
                        )
                    )
                }

                let askedByMember = lead.askedBy
                    .flatMap { byId[$0] }
                    .map { asker in
                        CrewMember(
                            session: asker,
                            role: .askedBy,
                            isCurrent: false,
                            traffic: CrewGraph.detectTraffic(
                                helper: lead,
                                lead: asker,
                                helperTimeline: conn.timeline(for: lead.id),
                                nowMs: nowMs
                            )
                        )
                    }

                let leadMember = CrewMember(
                    session: lead,
                    role: .lead,
                    isCurrent: false,
                    traffic: .none
                )

                return FleetFamily(lead: leadMember, helpers: helperMembers, askedBy: askedByMember)
            }
            .sorted { a, b in
                if a.sortRank != b.sortRank { return a.sortRank < b.sortRank }
                if a.latestUpdatedMs != b.latestUpdatedMs { return a.latestUpdatedMs > b.latestUpdatedMs }
                return a.id < b.id
            }

            let machineId = conn.credentials?.deviceId ?? "machine-\(idx)"
            return FleetMachine(
                id: machineId,
                host: conn.host.isEmpty ? "This Mac" : conn.host,
                isConnected: conn.state == .connected,
                families: families,
                connection: conn
            )
        }
        .sorted { a, b in
            if a.waitingCount != b.waitingCount { return a.waitingCount > b.waitingCount }
            if a.workingCount != b.workingCount { return a.workingCount > b.workingCount }
            return a.host.localizedCaseInsensitiveCompare(b.host) == .orderedAscending
        }
    }
}

/// A message another agent sent through Styrman (`styr ask`), as the receiving agent
/// read it: "Message from Claude (repo), sent through Styrman:\n\n<body>\n\n(Reply …)".
struct AgentMessage: Equatable {
    let sender: String   // "Claude (styrman)"
    let agent: AgentKind
    let body: String

    init?(_ text: String) {
        let prefix = "Message from "
        guard text.hasPrefix(prefix), let head = text.range(of: ", sent through Styrman:") else { return nil }
        sender = String(text[text.index(text.startIndex, offsetBy: prefix.count)..<head.lowerBound])
        var rest = String(text[head.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        if let tail = rest.range(of: "\n\n(Reply as you normally would", options: .backwards) {
            rest = String(rest[..<tail.lowerBound])
        }
        body = rest.trimmingCharacters(in: .whitespacesAndNewlines)
        let lower = sender.lowercased()
        agent = lower.hasPrefix("claude") ? .claude : lower.hasPrefix("codex") ? .codex
            : lower.hasPrefix("agy") ? .antigravity : .unknown
    }
}
