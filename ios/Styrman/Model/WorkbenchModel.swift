import Foundation

enum WorkbenchLayout: String, CaseIterable, Identifiable {
    case classic = "Classic", workbench = "Workbench"
    static let key = "sessionLayout"
    var id: String { rawValue }
}

/// Flattened hierarchy so only visible rows need views, even for large fleets.
struct WorkbenchTree {
    struct Row: Identifiable, Equatable {
        enum Kind: Equatable { case machine, repo, branch, agent(SessionSummary) }
        let id: String
        let title: String
        let depth: Int
        let kind: Kind
        let ancestors: [String]
    }
    struct Machine {
        let id: String
        let name: String
        let sessions: [SessionSummary]
        var branches: [String: String] = [:]
        var repositories: [String: String] = [:]
    }

    static func rows(_ machines: [Machine], collapsed: Set<String> = []) -> [Row] {
        var result: [Row] = []
        for machine in machines {
            let m = machine.id
            result.append(.init(id: m, title: machine.name, depth: 0, kind: .machine, ancestors: []))
            guard !collapsed.contains(m) else { continue }
            let repos = Dictionary(grouping: machine.sessions) { $0.ownBranchRepo ?? machine.repositories[$0.id] ?? $0.cwd ?? "No folder" }
            for repo in repos.keys.sorted() {
                let r = m + "/repo:" + repo
                result.append(.init(id: r, title: (repo as NSString).lastPathComponent, depth: 1, kind: .repo, ancestors: [m]))
                guard !collapsed.contains(r) else { continue }
                let branches = Dictionary(grouping: repos[repo] ?? []) {
                    $0.ownBranch ?? machine.branches[$0.id] ?? "Checkout (branch unknown)"
                }
                for branch in branches.keys.sorted() {
                    let b = r + "/branch:" + branch
                    result.append(.init(id: b, title: branch, depth: 2, kind: .branch, ancestors: [m, r]))
                    guard !collapsed.contains(b) else { continue }
                    for session in SessionSummary.byActivity(branches[branch] ?? []) {
                        result.append(.init(id: b + "/agent:" + session.id, title: session.name ?? session.title ?? session.agent.displayName,
                                            depth: 3, kind: .agent(session), ancestors: [m, r, b]))
                    }
                }
            }
        }
        return result
    }
}

struct WorkbenchTab: Codable, Hashable, Identifiable {
    enum Kind: String, Codable { case conversation, file, diff }
    let session: String
    var kind: Kind = .conversation
    var path: String = ""
    var id: Self { self }
}

struct WorkbenchTabs: Codable, Equatable {
    private(set) var tabs: [WorkbenchTab] = []
    private(set) var selected: WorkbenchTab?

    mutating func open(_ tab: WorkbenchTab) {
        if !tabs.contains(tab) { tabs.append(tab) }
        selected = tab
    }

    mutating func close(_ tab: WorkbenchTab) {
        guard let index = tabs.firstIndex(of: tab) else { return }
        tabs.remove(at: index)
        if selected == tab { selected = tabs.isEmpty ? nil : tabs[min(index, tabs.count - 1)] }
    }

    mutating func move(_ tab: WorkbenchTab, before other: WorkbenchTab) {
        guard tab != other, let index = tabs.firstIndex(of: tab), tabs.contains(other) else { return }
        tabs.remove(at: index)
        if let target = tabs.firstIndex(of: other) { tabs.insert(tab, at: target) }
    }

    mutating func select(_ index: Int) {
        if tabs.indices.contains(index) { selected = tabs[index] }
    }

    func saved() -> String {
        (try? JSONEncoder().encode(self)).flatMap { String(data: $0, encoding: .utf8) } ?? ""
    }

    static func restore(_ text: String) -> Self {
        guard let value = try? JSONDecoder().decode(Self.self, from: Data(text.utf8)) else { return .init() }
        var clean = Self()
        for tab in value.tabs { clean.open(tab) }
        if let selected = value.selected, clean.tabs.contains(selected) { clean.open(selected) }
        return clean
    }
}

enum WorkbenchMatch {
    /// Prefer a contiguous word hit, then a compact ordered subsequence.
    static func score(_ query: String, in title: String) -> Int? {
        let query = query.lowercased().trimmingCharacters(in: .whitespacesAndNewlines)
        let title = title.lowercased()
        guard !query.isEmpty else { return 0 }
        if let range = title.range(of: query) { return 1000 - title.distance(from: title.startIndex, to: range.lowerBound) }
        var iterator = query.makeIterator()
        var next = iterator.next(), first: Int?, last = 0
        for (i, c) in title.enumerated() where next != nil {
            if c == next {
                first = first ?? i
                last = i
                next = iterator.next()
            }
        }
        guard next == nil, let first else { return nil }
        return 500 - (last - first) - first
    }
}

struct WorkbenchProblem: Hashable, Identifiable {
    var file: String? = nil
    var line: Int? = nil
    var message: String
    var id: Self { self }

    static func parse(_ output: String) -> [Self] {
        let diagnostic = try! NSRegularExpression(pattern: #"^\s*(.+?):(\d+)(?::\d+)?:\s*(?:fatal )?error\b.*"#)
        let location = try! NSRegularExpression(pattern: #"^\s*(?:-->\s*|at\s+)?([^\s].*?):(\d+)(?::\d+)?\s*$"#)
        let panic = try! NSRegularExpression(pattern: #"panicked at (.+?):(\d+)(?::\d+)?:?"#)
        var result: [Self] = [], pending: String?
        func located(_ raw: String, _ regex: NSRegularExpression) -> (String, Int)? {
            guard let match = regex.firstMatch(in: raw, range: NSRange(raw.startIndex..., in: raw)),
                  let f = Range(match.range(at: 1), in: raw), let l = Range(match.range(at: 2), in: raw),
                  let line = Int(raw[l]) else { return nil }
            return (String(raw[f]), line)
        }
        for raw in output.components(separatedBy: .newlines) {
            let text = raw.trimmingCharacters(in: .whitespaces)
            if let (file, line) = located(raw, diagnostic) {
                result.append(.init(file: file, line: line, message: text)); pending = nil
            } else if let (file, line) = located(raw, panic) {
                result.append(.init(file: file, line: line, message: pending ?? text)); pending = nil
            } else if let message = pending, let (file, line) = located(raw, location) {
                result.append(.init(file: file, line: line, message: message)); pending = nil
            } else if text.hasPrefix("error:") || text.hasPrefix("error[") {
                if let pending { result.append(.init(message: pending)) }
                pending = text
            } else if text.hasPrefix("FAIL ") || (text.hasPrefix("test ") && text.hasSuffix("FAILED")) ||
                        (text.hasPrefix("Test Case") && text.contains("failed")) {
                if let pending { result.append(.init(message: pending)) }
                pending = text
            }
        }
        if let pending { result.append(.init(message: pending)) }
        var seen = Set<Self>()
        return result.filter { seen.insert($0).inserted }
    }
}
