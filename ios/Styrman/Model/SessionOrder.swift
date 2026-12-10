// User-chosen ordering for the session list: either grouped by status (default)
// or one fixed list whose order only changes when you rearrange it.

import Foundation
import Observation
import SwiftUI

@MainActor
@Observable
final class SessionOrder {
    static let shared = SessionOrder()

    enum Mode: String, CaseIterable, Sendable {
        case byStatus
        case fixed
    }

    private static let modeKey = "listOrder"
    private static let idsKey = "listOrderIds"

    @ObservationIgnored private let defaults: UserDefaults

    /// Whether the session list groups by status or stays in the user's fixed order.
    var mode: Mode {
        didSet {
            if mode != oldValue { defaults.set(mode.rawValue, forKey: Self.modeKey) }
        }
    }

    /// Top-level session ids in the user's chosen order.
    private(set) var ids: [String] {
        didSet {
            if ids != oldValue { defaults.set(ids, forKey: Self.idsKey) }
        }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        self.mode = defaults.string(forKey: Self.modeKey).flatMap(Mode.init(rawValue:)) ?? .byStatus
        self.ids = defaults.stringArray(forKey: Self.idsKey) ?? []
    }

    /// Top-level sessions in the user's order. New sessions go at the front (newest
    /// first by `createdMs`), and ids no longer present are dropped from the saved order.
    func arrange(_ sessions: [SessionSummary]) -> [SessionSummary] {
        let (ordered, next) = Self.arrange(saved: ids, sessions: sessions)
        if next != ids { ids = next }
        return ordered
    }

    /// Pure core of `arrange(_:)`: returns the ordered top-level sessions and the
    /// updated saved id list.
    /// How many arranged sessions are remembered (gone ones fall off the end).
    nonisolated static let remembered = 500

    nonisolated static func arrange(
        saved savedIn: [String],
        sessions: [SessionSummary]
    ) -> (ordered: [SessionSummary], newSavedIds: [String]) {
        let allIds = Set(sessions.map(\.id))
        let topLevel = sessions.filter { s in
            guard let parent = s.helperOf else { return true }
            return !allIds.contains(parent)
        }
        let byId = Dictionary(topLevel.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })

        var seen: Set<String> = []
        var kept: [SessionSummary] = []
        for id in savedIn where seen.insert(id).inserted {
            if let s = byId[id] { kept.append(s) }
        }

        let added = topLevel
            .filter { !seen.contains($0.id) }
            .sorted { a, b in
                if a.createdMs != b.createdMs { return a.createdMs > b.createdMs }
                return a.id > b.id
            }

        let ordered = added + kept
        // Sessions not in the list right now keep their place: before the list has
        // loaded, or while a machine is offline, they're only out of sight.
        var saved = added.map(\.id)
        var savedSeen = Set(saved)
        for id in savedIn where (byId[id] != nil || !allIds.contains(id)) && savedSeen.insert(id).inserted {
            saved.append(id)
        }
        return (ordered, Array(saved.prefix(Self.remembered)))
    }

    /// Reorder after a `List.onMove` over the shown top-level session ids.
    func move(fromOffsets source: IndexSet, toOffset destination: Int, in shown: [String]) {
        var moved = shown
        moved.move(fromOffsets: source, toOffset: destination)
        let shownSet = Set(moved)
        ids = moved + ids.filter { !shownSet.contains($0) }
    }

    /// The list in the saved order, without changing anything while the list is
    /// drawn: new sessions are remembered just after.
    func ordered(_ sessions: [SessionSummary]) -> [SessionSummary] {
        let (ordered, next) = Self.arrange(saved: ids, sessions: sessions)
        if next != ids { Task { @MainActor in if self.ids != next { self.ids = next } } }
        return ordered
    }

    /// Dropped on another session: it goes just above that one.
    func move(_ id: String, before target: String) {
        guard id != target else { return }
        var next = ids
        next.removeAll { $0 == id }
        next.insert(id, at: next.firstIndex(of: target) ?? 0)
        ids = next
    }

    func moveToTop(_ id: String) {
        var next = ids
        next.removeAll { $0 == id }
        next.insert(id, at: 0)
        ids = next
    }

    func moveToBottom(_ id: String) {
        var next = ids
        next.removeAll { $0 == id }
        next.append(id)
        ids = next
    }
}

/// Keyboard navigation uses the crew's displayed positions when both agents
/// are on the crew, otherwise the same chronological order as FamilyHost.
enum AgentNavigation {
    static func shouldSwitch(text: String, forced: Bool) -> Bool {
        forced || text.isEmpty
    }

    /// Pairwise ordering used by the conversation transition as well as navigation.
    static func neighbourDirection(from a: String, to b: String, sessions: [SessionSummary],
                                   crewPosition: (String, String) -> (Int, Int)?) -> Int? {
        if let (pa, pb) = crewPosition(a, b) { return pb > pa ? 1 : -1 }
        guard let sa = sessions.first(where: { $0.id == a }),
              let sb = sessions.first(where: { $0.id == b }),
              let cwd = sa.cwd, cwd == sb.cwd else { return nil }
        return (sb.createdMs, sb.id) > (sa.createdMs, sa.id) ? 1 : -1
    }

    static func target(from id: String, direction: Int, sessions: [SessionSummary],
                       position: (String) -> Int?) -> String? {
        guard let current = sessions.first(where: { $0.id == id }), let cwd = current.cwd else { return nil }
        let peers = sessions.filter { candidate in
            candidate.cwd == cwd && candidate.id != id &&
                neighbourDirection(from: id, to: candidate.id, sessions: sessions, crewPosition: { a, b in
                    guard let pa = position(a), let pb = position(b) else { return nil }
                    return (pa, pb)
                }) == direction
        }
        if let here = position(id) {
            let crew = peers.compactMap { s in position(s.id).map { (s.id, $0) } }
            if let closest = crew.min(by: { abs($0.1 - here) < abs($1.1 - here) }) { return closest.0 }
        }
        let ordered = peers.sorted { ($0.createdMs, $0.id) < ($1.createdMs, $1.id) }
        return direction < 0 ? ordered.last?.id : ordered.first?.id
    }
}

/// The visible conversation supplies these commands to the Go menu.
struct AgentKeyboardCommands {
    let plain: Bool
    let previous: (() -> Void)?
    let next: (() -> Void)?
}

extension FocusedValues {
    @Entry var agentKeyboardCommands: AgentKeyboardCommands?
}

/// Publishes agent keyboard commands without a redraw loop. The commands hold
/// closures, which differ on every render; handing a fresh value to
/// `focusedSceneValue` each time re-rendered the view that published it,
/// forever (on the iPhone, a session froze as it opened). The value is kept in
/// state and replaced only when `key` (what it would do) changes.
private struct StableAgentCommands: ViewModifier {
    let key: [String]
    let make: () -> AgentKeyboardCommands
    @State private var commands: AgentKeyboardCommands?

    func body(content: Content) -> some View {
        content
            .focusedSceneValue(\.agentKeyboardCommands, commands)
            .onChange(of: key, initial: true) { _, _ in commands = make() }
    }
}

extension View {
    /// `key` must change whenever the commands' targets or flags do.
    func agentKeyboardCommands(key: [String], _ make: @escaping () -> AgentKeyboardCommands) -> some View {
        modifier(StableAgentCommands(key: key, make: make))
    }
}

struct AgentNavigationCommands: View {
    @FocusedValue(\.agentKeyboardCommands) private var navigation

    var body: some View {
        Group {
            Button("Previous Agent") { navigation?.previous?() }
                .keyboardShortcut(.leftArrow, modifiers: .command)
                .disabled(navigation?.plain != true || navigation?.previous == nil)
            Button("Next Agent") { navigation?.next?() }
                .keyboardShortcut(.rightArrow, modifiers: .command)
                .disabled(navigation?.plain != true || navigation?.next == nil)
            Divider()
            Button("Previous Agent (Always)") { navigation?.previous?() }
                .keyboardShortcut(.leftArrow, modifiers: [.command, .option])
                .disabled(navigation?.previous == nil)
            Button("Next Agent (Always)") { navigation?.next?() }
                .keyboardShortcut(.rightArrow, modifiers: [.command, .option])
                .disabled(navigation?.next == nil)
        }
    }
}
