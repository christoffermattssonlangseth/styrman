// The pinned "Lead" row at the top of the session list: the master lead session and,
// under it, one line per repo (working / need you). Pure values built from the session
// summaries already in memory: no timelines, no observation. Shared by the iOS, Catalyst
// and native Mac lists, so nothing here uses iOS-only types.

import Foundation

struct LeadRepoLine: Equatable, Identifiable, Sendable {
    /// The repo's name (`InboxViewKeys.repo`): also what the list filters by.
    let repo: String
    let working: Int
    let needYou: Int

    var id: String { repo }

    /// "2 working · 1 needs you", or "quiet" when neither.
    var detail: String {
        var parts: [String] = []
        if working > 0 { parts.append("\(working) working") }
        if needYou > 0 { parts.append("\(needYou) need\(needYou == 1 ? "s" : "") you") }
        return parts.isEmpty ? "quiet" : parts.joined(separator: " · ")
    }
}

struct LeadRow: Equatable, Sendable {
    let session: SessionSummary
    let repos: [LeadRepoLine]

    /// The row for the newest live lead session, or nil when there is none (no row, no
    /// placeholder). A lead that is done does not count. Repo lines count the other
    /// sessions that are not done (helpers too: one asking needs you);
    /// repos needing you come first, then the busiest, then by name.
    static func build(from sessions: [SessionSummary]) -> LeadRow? {
        guard let lead = sessions
            .filter({ $0.role == "lead" && $0.status != .done })
            .max(by: { $0.updatedMs < $1.updatedMs })
        else { return nil }
        var counts: [String: (working: Int, needYou: Int)] = [:]
        for s in sessions where s.role != "lead" && s.status != .done {
            let repo = InboxViewKeys.repo(s)
            guard !repo.isEmpty else { continue }
            var c = counts[repo] ?? (0, 0)
            if s.status == .working { c.working += 1 }
            if s.status.needsUser { c.needYou += 1 }
            counts[repo] = c
        }
        let lines = counts
            .map { LeadRepoLine(repo: $0.key, working: $0.value.working, needYou: $0.value.needYou) }
            .sorted {
                if ($0.needYou > 0) != ($1.needYou > 0) { return $0.needYou > 0 }
                if $0.working != $1.working { return $0.working > $1.working }
                return $0.repo.localizedCaseInsensitiveCompare($1.repo) == .orderedAscending
            }
        return LeadRow(session: lead, repos: lines)
    }

    /// The sessions in `repo` (all of them when nil). The lead row itself stays
    /// whichever repo is chosen.
    static func filter(_ sessions: [SessionSummary], repo: String?) -> [SessionSummary] {
        guard let repo else { return sessions }
        return sessions.filter { InboxViewKeys.repo($0) == repo }
    }
}
