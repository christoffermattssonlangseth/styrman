// Saved Inbox views: named filters (repo, card kind, machine) over the Inbox's session
// cards, the "Next" order inside a view, and the stable order that keeps cards from
// jumping under your finger. All pure value types; the Inbox view owns the state.

import Foundation

/// What a session card in the Inbox is about.
enum InboxCardKind: String, Codable, CaseIterable, Identifiable, Sendable {
    case approval
    case question
    case failedChecks = "failed_checks"
    case finished

    var id: String { rawValue }

    var title: String {
        switch self {
        case .approval: "Approvals"
        case .question: "Questions"
        case .failedChecks: "Failed checks"
        case .finished: "Finished turns"
        }
    }

    /// An open question; an open approval (or a session that needs one); a finished turn
    /// whose project checks failed; any other finished turn.
    static func classify(_ session: SessionSummary, permission: PermissionItem?) -> InboxCardKind {
        if let permission {
            return permission.isQuestion ? .question : .approval
        }
        if session.status == .needsApproval { return .approval }
        if let checks = session.checks, checks.isBad { return .failedChecks }
        return .finished
    }
}

/// A saved filter. An empty set means "any", so a view with nothing chosen shows everything.
struct SavedInboxView: Codable, Equatable, Identifiable, Sendable {
    var id: String
    var name: String
    var repos: Set<String>
    var kinds: Set<InboxCardKind>
    var machines: Set<String>

    init(id: String = UUID().uuidString, name: String, repos: Set<String> = [],
         kinds: Set<InboxCardKind> = [], machines: Set<String> = []) {
        self.id = id
        self.name = name
        self.repos = repos
        self.kinds = kinds
        self.machines = machines
    }

    var isEmptyFilter: Bool { repos.isEmpty && kinds.isEmpty && machines.isEmpty }

    /// `machine` is the Mac's name (empty when unknown: it then only matches views that
    /// don't filter by machine).
    func matches(_ session: SessionSummary, kind: InboxCardKind, machine: String) -> Bool {
        if !repos.isEmpty && !repos.contains(InboxLabel.primary(session)) { return false }
        if !kinds.isEmpty && !kinds.contains(kind) { return false }
        if !machines.isEmpty && !machines.contains(machine) { return false }
        return true
    }

    /// The cards of `sessions` this view shows, in their given order.
    func apply(
        _ sessions: [SessionSummary],
        permissions: [String: PermissionItem],
        machine: (SessionSummary) -> String
    ) -> [SessionSummary] {
        sessions.filter { s in
            matches(s, kind: InboxCardKind.classify(s, permission: permissions[s.id]), machine: machine(s))
        }
    }
}

/// The saved views on this device (not synced). Empty by default.
enum SavedInboxViews {
    static let defaultsKey = "inbox.savedViews"

    static func load(from defaults: UserDefaults = .standard) -> [SavedInboxView] {
        guard let data = defaults.data(forKey: defaultsKey),
              let views = try? JSONDecoder().decode([SavedInboxView].self, from: data) else { return [] }
        return views
    }

    static func save(_ views: [SavedInboxView], to defaults: UserDefaults = .standard) {
        if views.isEmpty {
            defaults.removeObject(forKey: defaultsKey)
        } else if let data = try? JSONEncoder().encode(views) {
            defaults.set(data, forKey: defaultsKey)
        }
    }

    /// Adds `view`, or replaces the saved view with the same id.
    static func upserting(_ view: SavedInboxView, in views: [SavedInboxView]) -> [SavedInboxView] {
        var out = views
        if let i = out.firstIndex(where: { $0.id == view.id }) { out[i] = view } else { out.append(view) }
        return out
    }

    static func removing(id: String, from views: [SavedInboxView]) -> [SavedInboxView] {
        views.filter { $0.id != id }
    }

    /// A readable name for a view saved without one, e.g. "styrman: Approvals + Failed checks".
    static func suggestedName(repos: Set<String>, kinds: Set<InboxCardKind>, machines: Set<String>) -> String {
        let kindText = InboxCardKind.allCases.filter(kinds.contains).map(\.title).joined(separator: " + ")
        let scope = (repos.sorted() + machines.sorted()).joined(separator: ", ")
        switch (scope.isEmpty, kindText.isEmpty) {
        case (true, true): return "New view"
        case (false, true): return scope
        case (true, false): return kindText
        case (false, false): return "\(scope): \(kindText)"
        }
    }
}

/// The card after `id` in the order the Inbox shows, to open once you've answered it.
enum InboxNext {
    static func after(_ id: String, in shown: [String]) -> String? {
        guard let i = shown.firstIndex(of: id), shown.index(after: i) < shown.endIndex else { return nil }
        return shown[shown.index(after: i)]
    }
}

/// The order the Inbox shows its cards in. It stays as it was while you look: a card
/// that arrives is held back and counted ("N new"); a card that changes keeps its place.
/// `merge` takes the computed order as it is now. The order belongs to a `scope` (the
/// view and filter being looked at); another scope starts from what it computes.
struct InboxStableOrder: Equatable, Sendable {
    private(set) var shown: [String] = []
    private(set) var scope: String?

    /// What to show for `current` (the computed order): the cards already shown, in the
    /// shown order, then how many are new. Before the first merge, in another scope, or
    /// with nothing shown to protect, everything shows.
    func layout(current: [String], scope: String) -> (ids: [String], newCount: Int) {
        guard self.scope == scope else { return (current, 0) }
        let now = Set(current)
        let kept = shown.filter(now.contains)
        if kept.isEmpty { return (current, 0) }
        let known = Set(kept)
        return (kept, current.filter { !known.contains($0) }.count)
    }

    /// Show `current` as computed: new cards join in their place.
    mutating func merge(current: [String], scope: String) {
        shown = current
        self.scope = scope
    }

    /// The cards `current` no longer has drop out, so one that comes back later counts
    /// as new. Nothing is added; a new scope, or an empty screen, takes `current` as is.
    mutating func reconcile(current: [String], scope: String) {
        guard self.scope == scope else { merge(current: current, scope: scope); return }
        let now = Set(current)
        let kept = shown.filter(now.contains)
        if kept.isEmpty { shown = current } else if kept != shown { shown = kept }
    }
}
