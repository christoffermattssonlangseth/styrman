// The pinned "Lead" row at the top of the session list: the master lead session and,
// under it, one line per repo (working / need you). Pure values built from the session
// summaries already in memory: no timelines, no observation. Shared by the iOS, Catalyst
// and native Mac lists, so nothing here uses iOS-only types.

import Foundation

struct LeadRepoLine: Equatable, Identifiable, Sendable {
    /// The repo's identity (a full folder path): what the list filters by.
    let repo: String
    /// What the line says: the folder's name, with its parent folder when two repos share a name.
    let title: String
    let working: Int
    let needYou: Int

    var id: String { repo }

    /// "2 working · 1 needs you", or "idle" when neither.
    var detail: String {
        var parts: [String] = []
        if working > 0 { parts.append("\(working) working") }
        if needYou > 0 { parts.append("\(needYou) need\(needYou == 1 ? "s" : "") you") }
        return parts.isEmpty ? "idle" : parts.joined(separator: " · ")
    }
}

struct LeadRow: Equatable, Sendable {
    let session: SessionSummary
    let repos: [LeadRepoLine]
    /// Other live Lead sessions (older than `session`): never list rows of their own;
    /// the expanded Lead row shows them, newest first.
    var earlier: [SessionSummary] = []

    func earlierTitle(_ s: SessionSummary) -> String {
        let name = (s.name ?? "").isEmpty ? "Lead" : s.name!
        return "Earlier \(name)"
    }

    var collapsedRepos: ArraySlice<LeadRepoLine> {
        repos.prefix(5).prefix { $0.needYou > 0 || $0.working > 0 }
    }

    var hiddenRepoCount: Int { repos.count - collapsedRepos.count }

    func clearFilterTitle(for selectedRepo: String?) -> String? {
        guard let selectedRepo else { return nil }
        let title = repos.first { $0.repo == selectedRepo }?.title ?? selectedRepo
        return "Showing \(title) · show all"
    }

    var summary: String {
        let needingAttention = repos.count { $0.needYou > 0 }
        let working = repos.count { $0.working > 0 }
        var parts: [String] = []
        if needingAttention > 0 {
            parts.append(needingAttention == 1 ? "1 repo needs you" : "\(needingAttention) repos need you")
        }
        if working > 0 { parts.append("\(working) working") }
        return parts.isEmpty ? "All quiet" : parts.joined(separator: " · ")
    }

    var title: String {
        guard let name = session.name, !name.isEmpty else { return "Lead" }
        return name
    }
}

enum LeadRepoDisclosure {
    case folded, preview, all

    static let initial: Self = .folded

    var isExpanded: Bool { self != .folded }

    func visibleRepos(in row: LeadRow) -> ArraySlice<LeadRepoLine> {
        switch self {
        case .folded: []
        case .preview: row.collapsedRepos
        case .all: row.repos[...]
        }
    }
}

/// The Lead row and what the repo filter needs, worked out once per change of the
/// session list (in `Machines`), not on every list rebuild.
struct LeadIndex: Equatable, Sendable {
    /// Nil when there is no live lead: then nothing else here is filled in.
    let row: LeadRow?
    private let repoOf: [String: String]
    private let parentOf: [String: String]
    /// Live Leads other than the pinned one: left out of the list rows.
    private var foldedLeads: Set<String> = []

    static let none = LeadIndex(row: nil, repoOf: [:], parentOf: [:])

    /// A live (not done) lead session is the cheap test; the newest one wins.
    static func hasLead(in sessions: [SessionSummary]) -> Bool {
        sessions.contains { $0.role == "lead" && $0.status != .done }
    }

    /// The newest live Lead and its name (its own, else "Lead"); nil when none runs.
    static func liveLead(in sessions: [SessionSummary]) -> (id: String, name: String)? {
        guard let lead = sessions
            .filter({ $0.role == "lead" && $0.status != .done })
            .max(by: { $0.createdMs < $1.createdMs })
        else { return nil }
        let name = lead.name ?? ""
        return (lead.id, name.isEmpty ? "Lead" : name)
    }

    /// The repo a session belongs to: its own-branch repo or folder, widened to the
    /// outermost known repo root that contains it (a subfolder counts under its repo; two
    /// folders with the same name stay apart). `roots` adds known roots, such as pinned projects.
    static func repoKey(_ session: SessionSummary, roots: [String]) -> String {
        let ownRepo = normalizedRepo(session.ownBranchRepo)
        let path = ownRepo.isEmpty ? normalizedRepo(session.cwd) : ownRepo
        guard !path.isEmpty else { return "" }
        var found: String?
        for root in roots where path == root || path.hasPrefix(root + "/") {
            if found == nil || root.count < found!.count { found = root }
        }
        return found ?? path
    }

    private static func normalizedRepo(_ path: String?) -> String {
        var p = (path ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if let git = p.range(of: "/.git/") {
            p = git.lowerBound == p.startIndex ? "/" : String(p[..<git.lowerBound])
        }
        while p.count > 1, p.hasSuffix("/") { p.removeLast() }
        return p
    }

    static func build(from sessions: [SessionSummary], extraRoots: [String] = []) -> LeadIndex {
        // The pinned Lead is the newest one started, not the last one to move: a
        // replaced Lead still finishing its handoff must not keep the pin.
        let leads = sessions
            .filter { $0.role == "lead" && $0.status != .done }
            .sorted { ($0.createdMs, $0.updatedMs, $0.id) > ($1.createdMs, $1.updatedMs, $1.id) }
        guard let lead = leads.first else { return .none }
        // Leads replaced since this one started stay in its row while they wrap up
        // and once they have ended, so the list never shows two of them.
        let ended = sessions.filter {
            $0.role == "lead" && $0.status == .done && $0.updatedMs >= lead.createdMs
        }.sorted { ($0.updatedMs, $0.id) > ($1.updatedMs, $1.id) }
        let earlier = Array(leads.dropFirst()) + ended
        // Known roots: every own-branch repo, plus the caller's (pinned projects). The
        // outermost root wins, so a nested one folds into its parent repo.
        let roots = Array(Set(sessions.compactMap { $0.ownBranchRepo }.map(normalizedRepo) + extraRoots.map(normalizedRepo)))
            .filter { !$0.isEmpty && $0 != "/" }
        var repoOf: [String: String] = [:]
        var parentOf: [String: String] = [:]
        var counts: [String: (working: Int, needYou: Int)] = [:]
        for s in sessions {
            let key = repoKey(s, roots: roots)
            repoOf[s.id] = key
            if let parent = s.helperOf { parentOf[s.id] = parent }
            guard s.role != "lead", s.status != .done, !key.isEmpty else { continue }
            var c = counts[key] ?? (0, 0)
            if s.status == .needsApproval || s.terminalMenuOpen {
                c.needYou += 1
            } else if s.status == .working {
                c.working += 1
            }
            counts[key] = c
        }
        let names = counts.keys.reduce(into: [String: Int]()) { $0[lastName($1), default: 0] += 1 }
        let lines = counts
            .map { key, c in
                LeadRepoLine(repo: key, title: names[lastName(key)] ?? 0 > 1 ? twoNames(key) : lastName(key),
                             working: c.working, needYou: c.needYou)
            }
            .sorted {
                if ($0.needYou > 0) != ($1.needYou > 0) { return $0.needYou > 0 }
                if $0.working != $1.working { return $0.working > $1.working }
                if $0.title != $1.title { return $0.title.localizedCaseInsensitiveCompare($1.title) == .orderedAscending }
                return $0.repo < $1.repo
            }
        return LeadIndex(row: LeadRow(session: lead, repos: lines, earlier: earlier), repoOf: repoOf, parentOf: parentOf,
                         foldedLeads: Set(earlier.map(\.id)))
    }

    private static func lastName(_ path: String) -> String {
        path.split(separator: "/").last.map(String.init) ?? path
    }

    private static func twoNames(_ path: String) -> String {
        let parts = path.split(separator: "/")
        return parts.suffix(2).joined(separator: "/")
    }

    /// The sessions in `repo` (all repos when nil), including parents of its helpers.
    /// The pinned session is omitted from list rows by default.
    func filter(_ sessions: [SessionSummary], repo: String?, includePinnedLead: Bool = false) -> [SessionSummary] {
        guard let row else { return sessions }
        var hidden = foldedLeads
        if !includePinnedLead { hidden.insert(row.session.id) }
        guard let repo else {
            guard !hidden.isEmpty else { return sessions }
            return sessions.filter { !hidden.contains($0.id) }
        }
        var keep = Set(repoOf.filter { $0.value == repo }.keys)
        for id in Array(keep) {
            var parent = parentOf[id]
            var hops = 0
            while let p = parent, hops < 16 {
                keep.insert(p)
                parent = parentOf[p]
                hops += 1
            }
        }
        return sessions.filter { !hidden.contains($0.id) && keep.contains($0.id) }
    }
}
