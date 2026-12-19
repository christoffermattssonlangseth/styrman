import Foundation

/// Groups consecutive tool calls into a single collapsible run.
enum DisplayRow: Identifiable {
    case item(TimelineItem)
    case tools(id: String, [ToolItem])

    var id: String {
        switch self {
        case .item(let i): i.id
        case .tools(let id, _): id
        }
    }

    static func rows(_ items: [TimelineItem]) -> [DisplayRow] {
        var out: [DisplayRow] = []
        var run: [(String, ToolItem)] = []
        func flush() {
            if let first = run.first {
                out.append(.tools(id: first.0, run.map(\.1)))
            }
            run = []
        }
        for item in items {
            if case .tool(let id, let t) = item {
                run.append((id, t))
            } else {
                flush()
                out.append(.item(item))
            }
        }
        flush()
        return out
    }
}

/// Parses peer-agent ask/reply notices in a session's timeline.
struct PeerNote: Equatable {
    enum Kind: Equatable { case asked(started: Bool), replied, noReply }
    let kind: Kind
    let agent: AgentKind
    let repo: String
    let text: String

    init(kind: Kind, agent: AgentKind, repo: String, text: String) {
        (self.kind, self.agent, self.repo, self.text) = (kind, agent, repo, text)
    }

    /// "Codex (reCORD)".
    var who: String { "\(agent.displayName) (\(repo))" }

    init?(_ note: String) {
        func split(_ s: Substring) -> (AgentKind, String)? {
            guard let open = s.lastIndex(of: "("), s.hasSuffix(")") else { return nil }
            let name = s[..<open].trimmingCharacters(in: .whitespaces).lowercased()
            let agent: AgentKind = name.hasPrefix("claude") ? .claude : name.hasPrefix("codex") ? .codex
                : name.hasPrefix("agy") || name.hasPrefix("antigravity") ? .antigravity : .unknown
            guard agent != .unknown else { return nil }
            return (agent, String(s[s.index(after: open)..<s.index(before: s.endIndex)]))
        }
        let n = note[...]
        if let r = n.range(of: ") replied: "), let who = split(n[..<n.index(after: r.lowerBound)]) {
            (kind, agent, repo, text) = (.replied, who.0, who.1, String(n[r.upperBound...]))
        } else if n.hasPrefix("Asked "), let r = n.range(of: "): "),
                  let who = split(n[n.index(n.startIndex, offsetBy: 6)..<n.index(after: r.lowerBound)]) {
            (kind, agent, repo, text) = (.asked(started: false), who.0, who.1, String(n[r.upperBound...]))
        } else if n.hasPrefix("Started "), let r = n.range(of: ") for this and asked: "),
                  let who = split(n[n.index(n.startIndex, offsetBy: 8)..<n.index(after: r.lowerBound)]) {
            (kind, agent, repo, text) = (.asked(started: true), who.0, who.1, String(n[r.upperBound...]))
        } else if n.hasPrefix("No reply from "), n.hasSuffix(" in time"),
                  let who = split(n.dropFirst(14).dropLast(8)) {
            (kind, agent, repo, text) = (.noReply, who.0, who.1, "")
        } else {
            return nil
        }
    }

    static func exchanges(_ items: [TimelineItem]) -> [PeerExchange] {
        var asks: [String: (id: String, text: String)] = [:]
        var out: [PeerExchange] = []
        for item in items {
            guard case .notice(let id, let text, _, let at) = item, let note = PeerNote(text) else { continue }
            switch note.kind {
            case .asked: asks[note.who] = (id, note.text)
            case .replied:
                if let ask = asks.removeValue(forKey: note.who) {
                    out.append(PeerExchange(id: id, askId: ask.id, agent: note.agent, repo: note.repo,
                                            question: ask.text, answer: note.text, at: at))
                }
            case .noReply: asks[note.who] = nil
            }
        }
        return out
    }

    static func openAsks(_ items: [TimelineItem]) -> Set<String> {
        var open: [String: String] = [:]
        for item in items {
            guard case .notice(let id, let text, _, _) = item, let note = PeerNote(text) else { continue }
            switch note.kind {
            case .asked: open[note.who] = id
            case .replied, .noReply: open[note.who] = nil
            }
        }
        return Set(open.values)
    }

    static func helper(_ agent: AgentKind, repo: String, asker: String, in sessions: [SessionSummary]) -> SessionSummary? {
        let same = sessions.filter { $0.agent == agent && $0.repoName == repo && $0.id != asker }
        func newest(_ xs: [SessionSummary]) -> SessionSummary? { xs.max { $0.updatedMs < $1.updatedMs } }
        return newest(same.filter { $0.helperOf == asker }) ?? newest(same.filter { $0.status != .done }) ?? newest(same)
    }
}

/// One question to another agent and its answer.
struct PeerExchange: Identifiable, Equatable {
    let id: String
    let askId: String
    let agent: AgentKind
    let repo: String
    let question: String
    let answer: String
    var at: Date = .distantPast

    static let roundGap: TimeInterval = 20 * 60

    static func rounds(_ xs: [PeerExchange]) -> [[PeerExchange]] {
        var out: [[PeerExchange]] = []
        for x in xs {
            if let last = out.last?.last, x.at.timeIntervalSince(last.at) <= roundGap {
                out[out.count - 1].append(x)
            } else {
                out.append([x])
            }
        }
        return out
    }

    static func gist(_ round: [PeerExchange]) -> String? {
        guard let a = round.last?.answer else { return nil }
        let line = a.split(whereSeparator: \.isNewline).first.map(String.init)?
            .replacingOccurrences(of: "**", with: "").replacingOccurrences(of: "#", with: "")
            .trimmingCharacters(in: .whitespaces) ?? ""
        return line.isEmpty ? nil : String(line.prefix(110))
    }

    var cutShort: Bool { answer.hasSuffix("…") }

    var folds: Bool { answer.count > 180 || answer.split(whereSeparator: \.isNewline).count > 4 }

    static func fullAnswers(for answers: Set<String>, in items: [TimelineItem]) -> [String: String] {
        var unresolved: [String: String] = [:]
        for answer in answers where answer.hasSuffix("…") {
            let head = String(answer.dropLast()).trimmingCharacters(in: .whitespacesAndNewlines)
            if head.count >= 20 { unresolved[answer] = head }
        }
        guard !unresolved.isEmpty else { return [:] }
        var found: [String: String] = [:]
        for case let .assistant(_, text, _) in items.reversed() {
            let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
            for (answer, head) in unresolved where t.hasPrefix(head) && t.count > head.count {
                found[answer] = t
                unresolved.removeValue(forKey: answer)
            }
            if unresolved.isEmpty { break }
        }
        return found
    }
}

/// Grouping and ordering of sessions across machines.
enum SessionSection: Comparable {
    case working, needsYou, done

    static let displayOrder: [SessionSection] = [.needsYou, .working, .done]

    var title: String {
        switch self {
        case .needsYou: "Needs you"
        case .working: "Working"
        case .done: "Done"
        }
    }

    static let legacyNeedsTitle = "Needs attention"

    static func migrateFolded(_ keys: Set<String>) -> Set<String> {
        guard keys.contains(legacyNeedsTitle) else { return keys }
        var out = keys
        out.remove(legacyNeedsTitle)
        out.insert(SessionSection.needsYou.title)
        return out
    }

    static func of(_ s: SessionSummary, in all: [SessionSummary]) -> SessionSection {
        let families = SessionFamilies(all)
        let top = families.root(of: s)
        let family = all.filter { $0.id == top || families.root(of: $0) == top } + [s]
        if family.contains(where: { $0.status == .needsApproval || $0.status == .error }) { return .needsYou }
        return family.map(own).min() ?? own(s)
    }

    static func own(_ s: SessionSummary) -> SessionSection {
        if s.isResting { return .done }
        switch s.status {
        case .needsApproval, .waiting, .error: return .needsYou
        case .working: return .working
        case .done, .unknown: return .done
        }
    }

    static func sections(_ all: [SessionSummary]) -> [String: SessionSection] {
        SessionFamilies(all).sections(all)
    }
}

/// Relationships within a particular set of sessions. A filtered list has its
/// own index because a helper whose parent is outside the list stands on its own.
struct SessionFamilies {
    private let byID: [String: SessionSummary]
    private let children: [String: [SessionSummary]]
    private let roots: [String: String]
    private let hasDuplicateIDs: Bool

    var count: Int { byID.count }
    func contains(_ id: String) -> Bool { byID[id] != nil }
    func helpers(of id: String) -> [SessionSummary] { children[id] ?? [] }
    func rootID(for id: String) -> String { roots[id] ?? id }

    private enum Root {
        case found(String)
        case cycle
    }

    init(_ sessions: [SessionSummary]) {
        let byID = Dictionary(sessions.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        self.byID = byID
        hasDuplicateIDs = byID.count != sessions.count

        var children: [String: [SessionSummary]] = [:]
        for s in sessions {
            if let parent = s.helperOf, parent != s.id { children[parent, default: []].append(s) }
        }
        self.children = children.mapValues { $0.sorted(by: SessionSummary.newerFirst) }

        var resolved: [String: Root] = [:]
        var roots: [String: String] = [:]
        for s in sessions {
            if hasDuplicateIDs {
                roots[s.id] = Self.walkRoot(of: s, in: byID)
                continue
            }
            var current = s
            var path: [String] = []
            var seen: Set<String> = []
            while resolved[current.id] == nil, seen.insert(current.id).inserted {
                path.append(current.id)
                guard let up = current.helperOf, let parent = byID[up] else {
                    resolved[current.id] = .found(current.id)
                    break
                }
                current = parent
            }
            let result = resolved[current.id] ?? .cycle
            for id in path { resolved[id] = result }
            if case .found(let root) = result { roots[s.id] = root } else { roots[s.id] = s.id }
        }
        self.roots = roots
    }

    func root(of s: SessionSummary) -> String {
        if !hasDuplicateIDs, let known = byID[s.id], known.helperOf == s.helperOf {
            return rootID(for: s.id)
        }
        return Self.walkRoot(of: s, in: byID)
    }

    /// Also used for a summary outside the index and for ambiguous IDs.
    private static func walkRoot(of s: SessionSummary, in byID: [String: SessionSummary]) -> String {
        var current = s
        var seen: Set<String> = [s.id]
        while let up = current.helperOf, let parent = byID[up] {
            guard seen.insert(parent.id).inserted else { return s.id }
            current = parent
        }
        return current.id
    }

    func activity(_ sessions: [SessionSummary]) -> [String: Int64] {
        var latest: [String: Int64] = [:]
        for s in sessions {
            let r = root(of: s)
            guard s.id == r || s.status == .needsApproval || s.status == .error else { continue }
            latest[r] = max(latest[r] ?? .min, s.spokeOrUpdatedMs)
        }
        return latest
    }

    func byActivity(_ sessions: [SessionSummary]) -> [SessionSummary] {
        let latest = activity(sessions)
        return sessions.sorted { a, b in
            let ra = rootID(for: a.id), rb = rootID(for: b.id)
            let la = latest[ra] ?? a.spokeOrUpdatedMs, lb = latest[rb] ?? b.spokeOrUpdatedMs
            if la != lb { return la > lb }
            if ra != rb { return ra > rb }
            if (a.id == ra) != (b.id == rb) { return a.id == ra }
            return SessionSummary.newerFirst(a, b)
        }
    }

    func sections(_ sessions: [SessionSummary]) -> [String: SessionSection] {
        var own: [String: SessionSection] = [:]
        var promoted: Set<String> = []
        for s in sessions {
            let root = root(of: s)
            own[root] = min(own[root] ?? .done, SessionSection.own(s))
            if s.status == .needsApproval || s.status == .error { promoted.insert(root) }
        }
        return roots.mapValues { promoted.contains($0) ? .needsYou : own[$0] ?? .done }
    }
}

extension SessionSummary {
    static func newerFirst(_ a: SessionSummary, _ b: SessionSummary) -> Bool {
        a.createdMs != b.createdMs ? a.createdMs > b.createdMs : a.id > b.id
    }

    var spokeOrUpdatedMs: Int64 { spokeMs ?? updatedMs }

    static func byActivity(_ all: [SessionSummary]) -> [SessionSummary] {
        SessionFamilies(all).byActivity(all)
    }

    var isResting: Bool { helperOf != nil && status == .waiting }
}

enum CommitText {
    /// "Committed abc1234 Fix the parser and pushed", "Pushed".
    static func result(commit: String?, pushed: Bool) -> String {
        switch (commit, pushed) {
        case (let c?, true): return "Committed \(c) and pushed"
        case (let c?, false): return "Committed \(c)"
        default: return "Pushed"
        }
    }

    static func push(_ ahead: Int) -> String {
        "Push \(ahead) commit\(ahead == 1 ? "" : "s")"
    }
}

func shortPath(_ p: String) -> String {
    if let r = p.range(of: #"^/Users/[^/]+"#, options: .regularExpression) {
        return "~" + p[r.upperBound...]
    }
    return p
}

enum HelperNavigation {
    /// The path after going to `id`: cut back to it when it's already in the path
    /// (Claude → agy, then "agy is helping Claude" goes back to Claude), else pushed.
    nonisolated static func go(to id: String, in path: [String]) -> [String] {
        if let i = path.firstIndex(of: id) { return Array(path.prefix(i + 1)) }
        return path + [id]
    }
}


/// Sessions nothing has happened in for a while, folded away at the bottom of the
/// list so the ones in play stand out. A whole family (a session and its helpers)
/// goes together, and only when none of it is working, asking for approval or in
/// error, and its newest activity is older than `after`.
enum QuietSessions {
    static let after: TimeInterval = 2 * 60 * 60
    static let title = "Quiet"

    static func split(_ items: [SessionSummary], families: SessionFamilies? = nil,
                      nowMs: Int64) -> (busy: [SessionSummary], quiet: [SessionSummary]) {
        let cutoff = nowMs - Int64(after * 1000)
        let families = families ?? SessionFamilies(items)
        var rootOf: [String: String] = [:]
        var live: Set<String> = []
        var latest: [String: Int64] = [:]
        for s in items {
            let r = families.root(of: s)
            rootOf[s.id] = r
            latest[r] = max(latest[r] ?? .min, s.spokeOrUpdatedMs)
            if s.status == .working || s.status == .needsApproval || s.status == .error { live.insert(r) }
        }
        let quietRoots = Set(latest.filter { !live.contains($0.key) && $0.value < cutoff }.map(\.key))
        let isQuiet = { (s: SessionSummary) in quietRoots.contains(rootOf[s.id] ?? s.id) }
        return (items.filter { !isQuiet($0) }, items.filter(isQuiet))
    }
}
