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

    static func full(_ answer: String, in items: [TimelineItem]) -> String? {
        guard answer.hasSuffix("…") else { return nil }
        let head = String(answer.dropLast()).trimmingCharacters(in: .whitespacesAndNewlines)
        guard head.count >= 20 else { return nil }
        for case let .assistant(_, text, _) in items.reversed() {
            let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
            if t.count > head.count, t.hasPrefix(head) { return t }
        }
        return nil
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
        let top = root(of: s, in: all)
        let family = all.filter { $0.id == top.id || root(of: $0, in: all).id == top.id } + [s]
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
        var rootOf: [String: String] = [:]
        var families: [String: [SessionSummary]] = [:]
        for s in all {
            let r = root(of: s, in: all).id
            rootOf[s.id] = r
            families[r, default: []].append(s)
        }
        var byRoot: [String: SessionSection] = [:]
        var out: [String: SessionSection] = [:]
        for s in all {
            let r = rootOf[s.id] ?? s.id
            if let known = byRoot[r] {
                out[s.id] = known
                continue
            }
            let family = families[r] ?? [s]
            let section = family.contains { $0.status == .needsApproval || $0.status == .error } ? .needsYou : family.map(own).min() ?? own(s)
            byRoot[r] = section
            out[s.id] = section
        }
        return out
    }

    static func root(of s: SessionSummary, in all: [SessionSummary]) -> SessionSummary {
        var current = s
        var seen: Set<String> = [s.id]
        while let up = current.helperOf, let parent = all.first(where: { $0.id == up }) {
            if seen.contains(parent.id) { return s }
            seen.insert(parent.id)
            current = parent
        }
        return current
    }
}

extension SessionSummary {
    static func newerFirst(_ a: SessionSummary, _ b: SessionSummary) -> Bool {
        a.createdMs != b.createdMs ? a.createdMs > b.createdMs : a.id > b.id
    }

    var spokeOrUpdatedMs: Int64 { spokeMs ?? updatedMs }

    static func familyActivity(_ all: [SessionSummary]) -> (roots: [String: String], latest: [String: Int64]) {
        var rootOf: [String: String] = [:]
        var latest: [String: Int64] = [:]
        for s in all {
            let r = SessionSection.root(of: s, in: all).id
            rootOf[s.id] = r
            guard s.id == r || s.status == .needsApproval || s.status == .error else { continue }
            latest[r] = max(latest[r] ?? .min, s.spokeOrUpdatedMs)
        }
        return (rootOf, latest)
    }

    static func byActivity(_ all: [SessionSummary]) -> [SessionSummary] {
        let (rootOf, latest) = familyActivity(all)
        return all.sorted { a, b in
            let ra = rootOf[a.id] ?? a.id, rb = rootOf[b.id] ?? b.id
            let la = latest[ra] ?? a.spokeOrUpdatedMs, lb = latest[rb] ?? b.spokeOrUpdatedMs
            if la != lb { return la > lb }
            if ra != rb { return ra > rb }
            if (a.id == ra) != (b.id == rb) { return a.id == ra }
            return newerFirst(a, b)
        }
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

    static func split(_ items: [SessionSummary], nowMs: Int64) -> (busy: [SessionSummary], quiet: [SessionSummary]) {
        let cutoff = nowMs - Int64(after * 1000)
        var rootOf: [String: String] = [:]
        var live: Set<String> = []
        var latest: [String: Int64] = [:]
        for s in items {
            let r = SessionSection.root(of: s, in: items).id
            rootOf[s.id] = r
            latest[r] = max(latest[r] ?? .min, s.spokeOrUpdatedMs)
            if s.status == .working || s.status == .needsApproval || s.status == .error { live.insert(r) }
        }
        let quietRoots = Set(latest.filter { !live.contains($0.key) && $0.value < cutoff }.map(\.key))
        let isQuiet = { (s: SessionSummary) in quietRoots.contains(rootOf[s.id] ?? s.id) }
        return (items.filter { !isQuiet($0) }, items.filter(isQuiet))
    }
}
