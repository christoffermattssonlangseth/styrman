import Foundation

/// The session list's Work row and the Work list behind it, across machines:
/// worked out in `Machines` when a machine's `work_overview` arrives, so list
/// bodies only read it (like `LeadIndex`).
struct WorkIndex: Equatable, Sendable {
    struct Row: Equatable, Sendable, Identifiable {
        let entry: WorkEntry
        /// The machine it is on (`Credentials.deviceId`), to open it there.
        let machine: String
        /// That machine's name, when there's more than one to tell apart.
        let host: String?

        var id: String { "\(machine)/\(entry.id)" }
    }

    let counts: WorkOverview.Counts
    /// Needs you, then active, then ready and recent; newest first in each.
    let rows: [Row]
    /// Rows the Macs left out past their bound.
    let more: Int

    static let none = WorkIndex(counts: .init(), rows: [], more: 0)

    /// Shown while something needs you or is under way; a list of only finished
    /// things stays out of the way.
    var shown: Bool { counts.needsYou > 0 || counts.active > 0 }

    /// "1 needs you · 3 active · 1 ready", needs you first; nothing for zero.
    var line: String {
        var parts: [String] = []
        if counts.needsYou > 0 { parts.append("\(counts.needsYou) needs you") }
        if counts.active > 0 { parts.append("\(counts.active) active") }
        if counts.ready > 0 { parts.append("\(counts.ready) ready") }
        return parts.joined(separator: " · ")
    }

    /// `overviews`: each machine's id, name and latest list.
    static func build(_ overviews: [(machine: String, host: String, overview: WorkOverview)]) -> WorkIndex {
        let several = overviews.count > 1
        var counts = WorkOverview.Counts()
        var rows: [Row] = []
        var more = 0
        for (machine, host, overview) in overviews {
            counts.needsYou += overview.counts.needsYou
            counts.active += overview.counts.active
            counts.ready += overview.counts.ready
            more += overview.more
            rows += overview.entries.map { Row(entry: $0, machine: machine, host: several ? host : nil) }
        }
        rows.sort(by: Self.before)
        return WorkIndex(counts: counts, rows: rows, more: more)
    }

    private static func before(_ a: Row, _ b: Row) -> Bool {
        if a.entry.group != b.entry.group { return a.entry.group < b.entry.group }
        return a.entry.atMs > b.entry.atMs
    }
}
