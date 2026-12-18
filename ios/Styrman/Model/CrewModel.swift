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

    /// The collapsed web never draws finished helpers. They remain available
    /// in the expanded web and in the original conversation-switching order.
    static let maxShownHelpers = 8
    static let maxCompactHelpers = 5

    var currentMember: CrewMember { members.first(where: \.isCurrent) ?? lead }
    var workingHelperCount: Int { helpers.filter(\.isWorking).count }
    var waitingHelperCount: Int { helpers.filter(\.isWaitingForUser).count }
    var doneHelperCount: Int { helpers.filter(\.isDone).count }

    var shownHelpers: [CrewMember] {
        let active = helpers.filter { !$0.isDone }
        let rank: (CrewMember) -> Int = { $0.isCurrent ? -1 : $0.isWaitingForUser ? 0 : $0.isWorking ? 1 : 2 }
        let keep = Set(active.enumerated()
            .sorted { (rank($0.element), $0.offset) < (rank($1.element), $1.offset) }
            .prefix(Self.maxShownHelpers).map(\.offset))
        return active.enumerated().filter { keep.contains($0.offset) }.map(\.element)
    }

    /// The current agent has its own avatar; use the remaining slots for
    /// actionable helpers, in priority order without changing navigation order.
    var compactHelpers: [CrewMember] {
        let others = helpers.filter { !$0.isCurrent && !$0.isDone }
        return Array((others.filter(\.isWaitingForUser) + others.filter(\.isWorking)
                      + others.filter { !$0.isWaitingForUser && !$0.isWorking })
            .prefix(Self.maxCompactHelpers))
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

    /// Keep the conversation glide in the original neighbour order, even when
    /// a helper is hidden by the compact web or reached from the expanded web.
    func position(of id: String) -> Int? {
        let split = helpers.count / 2
        let row = (askedBy.map { [$0] } ?? []) + Array(helpers.prefix(split)) + [lead] + Array(helpers.dropFirst(split))
        return row.firstIndex { $0.id == id }
    }

    /// A node keeps its session ID as the navigation target in either web.
    var members: [CrewMember] { [lead] + helpers + (askedBy.map { [$0] } ?? []) }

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
            // From the end back to the last ask: this runs on every token a helper
            // streams, so it must not walk a long conversation from the start.
            var lastAskIndex: Int?
            var lastReplyAfterAskIndex: Int?
            var replyAfter: Int?
            for idx in items.indices.reversed() {
                switch items[idx] {
                case .user(_, let text, _, _, _):
                    if AgentMessage(text) != nil {
                        lastAskIndex = idx
                        lastReplyAfterAskIndex = replyAfter
                    }
                case .assistant:
                    if replyAfter == nil { replyAfter = idx }
                default:
                    break
                }
                if lastAskIndex != nil { break }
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

// MARK: - Web geometry

/// Geometry is independent of the animation clock. A wide ellipse has very
/// uneven spacing at equal angles, so sample by arc length instead.
struct CrewWebLayout {
    struct Node: Identifiable {
        let member: CrewMember
        let center: CGPoint
        let avatarSize: CGFloat
        var id: String { member.id }
        var frame: CGRect {
            let side = avatarSize + 10
            return CGRect(x: center.x - side / 2, y: center.y - side / 2,
                          width: side, height: side)
        }
    }

    let nodes: [Node]
    let center: CGPoint
    let radii: CGSize
    let bounds: CGRect
    let expanded: Bool

    init(graph: CrewGraph, size: CGSize, expanded: Bool = false, helpers: [CrewMember]? = nil) {
        self.expanded = expanded
        let helpers = helpers ?? graph.shownHelpers
        let left: CGFloat = graph.askedBy == nil ? 4 : (expanded ? 68 : 50)
        let right: CGFloat = expanded ? 4 : 36
        let area = CGRect(x: left, y: 0, width: max(1, size.width - left - right), height: size.height)
        bounds = area
        let center = CGPoint(x: area.midX, y: area.midY)
        self.center = center
        let count = helpers.count
        let initialSize: CGFloat = expanded ? 30 : count <= 6 ? 20 : count <= 10 ? 17 : 14
        let leadSize: CGFloat = expanded ? 42 : 26
        var helperSize = initialSize
        var bestNodes: [Node] = []
        var bestRadii = CGSize.zero

        // Try a handful of rotations to keep the tips of the ellipse clear.
        // At very narrow widths, reduce avatars rather than discarding nodes.
        while helperSize >= 10 {
            let margin = (helperSize + 10) / 2 + 3
            let rx = max(1, area.width / 2 - margin - (expanded ? 26 : 0))
            let ry = max(1, area.height / 2 - margin - (expanded ? 26 : 0))
            let radius = CGSize(width: rx, height: ry)
            var samples = [CGPoint(x: rx, y: 0)]
            var lengths: [CGFloat] = [0]
            for i in 1...240 {
                let a = Double(i) * 2 * .pi / 240
                let p = CGPoint(x: rx * cos(a), y: ry * sin(a))
                let prev = samples.last!
                lengths.append(lengths.last! + hypot(p.x - prev.x, p.y - prev.y))
                samples.append(p)
            }
            let length = lengths.last!
            var bestClearance = -CGFloat.infinity
            func consider(_ points: [CGPoint]) {
                var candidate = [Node(member: graph.lead, center: center, avatarSize: leadSize)]
                for (member, p) in zip(helpers, points) {
                    let radial: CGFloat = member.isDone ? 1 : member.isWaitingForUser ? 0.86 : 0.94
                    candidate.append(Node(member: member,
                                          center: CGPoint(x: center.x + radial * p.x,
                                                          y: center.y + radial * p.y),
                                          avatarSize: helperSize))
                }
                var clearance = CGFloat.infinity
                for i in candidate.indices {
                    for j in candidate.indices where j > i {
                        let a = candidate[i].frame
                        let b = candidate[j].frame
                        clearance = min(clearance, max(abs(a.midX - b.midX) - (a.width + b.width) / 2,
                                                       abs(a.midY - b.midY) - (a.height + b.height) / 2))
                    }
                }
                if clearance > bestClearance {
                    bestClearance = clearance
                    bestNodes = candidate
                    bestRadii = radius
                }
            }
            for rotation in 0..<max(1, count == 2 ? 1 : 24) {
                let points = helpers.indices.map { index in
                    let fraction = (CGFloat(index) + CGFloat(rotation) / 24) / CGFloat(max(1, count))
                    let distance = (length * (0.5 + fraction)).truncatingRemainder(dividingBy: length)
                    let sample = lengths.firstIndex(where: { $0 >= distance }) ?? 0
                    return samples[sample]
                }
                consider(points)
            }
            // In the shallow phone header, make room on either side of the
            // spider instead of crowding the top and bottom of its avatar.
            if !expanded, count >= 3 {
                for endpoints in 0...2 {
                    let remaining = count - endpoints
                    for inner in [0.27, 0.34, 0.41] {
                        for outer in [0.72, 0.82, 0.91] {
                            var points: [CGPoint] = []
                            if endpoints >= 1 { points.append(CGPoint(x: -rx, y: 0)) }
                            if endpoints == 2 { points.append(CGPoint(x: rx, y: 0)) }
                            for row in 0...1 {
                                let rowCount = row == 0 ? (remaining + 1) / 2 : remaining / 2
                                for side in 0...1 {
                                    let onSide = side == row ? (rowCount + 1) / 2 : rowCount / 2
                                    for i in 0..<onSide {
                                        let fraction = onSide == 1 ? (inner + outer) / 2
                                            : inner + (outer - inner) * Double(i) / Double(onSide - 1)
                                        let x = rx * fraction * (side == 0 ? -1 : 1)
                                        let y = ry * sqrt(1 - fraction * fraction) * (row == 0 ? -1 : 1)
                                        points.append(CGPoint(x: x, y: y))
                                    }
                                }
                            }
                            // Begin at the left tip and follow the threads clockwise.
                            points.sort {
                                atan2($0.y / ry, $0.x / rx) < atan2($1.y / ry, $1.x / rx)
                            }
                            consider(points)
                        }
                    }
                }
            }
            if bestClearance >= 2 || helperSize == 10 { break }
            helperSize -= 1
        }
        if let asker = graph.askedBy {
            bestNodes.append(Node(member: asker, center: CGPoint(x: left / 2, y: center.y),
                                  avatarSize: expanded ? 26 : 18))
        }
        nodes = bestNodes
        radii = bestRadii
    }

    /// Place the current agent's name beside its avatar, choosing the nearby
    /// space with least interference. The pill itself never covers a node.
    func markerCenter(for node: Node, size: CGSize) -> CGPoint {
        let gap: CGFloat = 2
        let dx = node.frame.width / 2 + size.width / 2 + gap
        let dy = node.frame.height / 2 + size.height / 2 + gap
        let p = node.center
        let candidates = [
            CGPoint(x: p.x + dx, y: p.y), CGPoint(x: p.x - dx, y: p.y),
            CGPoint(x: p.x, y: p.y + dy), CGPoint(x: p.x, y: p.y - dy)
        ].map { point in
            CGPoint(x: min(max(point.x, size.width / 2 + 2), bounds.maxX - size.width / 2 - 2),
                    y: min(max(point.y, size.height / 2 + 2), bounds.maxY - size.height / 2 - 2))
        }
        func overlap(_ point: CGPoint) -> CGFloat {
            let rect = CGRect(x: point.x - size.width / 2, y: point.y - size.height / 2,
                              width: size.width, height: size.height)
            return nodes.reduce(0) { total, other in
                let intersection = rect.intersection(other.frame)
                return total + (intersection.isNull ? 0 : intersection.width * intersection.height)
            }
        }
        return candidates.min { overlap($0) < overlap($1) } ?? p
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
