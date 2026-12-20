// Shared notes (what rules became): short notes per repo, and global ones, that
// every agent (Claude, Codex, agy) is given at its start. Agents propose notes
// with `styr notes propose`; a proposal reaches no agent until the user adds it.

import Foundation

struct Note: Codable, Hashable, Identifiable, Sendable {
    let id: Int64
    let revision: Int64?
    /// Empty: everywhere. Otherwise a repo's root folder.
    let scope: String
    let text: String
    /// "you", a person in team mode, or the agent ("Claude").
    let by: String
    let agent: AgentKind?
    let session: String?
    let createdMs: Int64
    let updatedMs: Int64
    let pinned: Bool
    /// An agent's (or team member's) proposal waiting for a decision.
    let proposed: Bool

    var isGlobal: Bool { scope.isEmpty }
    var scopeName: String { NoteBook.scopeName(scope) }

    enum CodingKeys: String, CodingKey {
        case id, revision, scope, text, by, agent, session, pinned, proposed
        case createdMs = "created_ms", updatedMs = "updated_ms"
    }

    init(id: Int64, scope: String, text: String, by: String = "you", agent: AgentKind? = nil,
         session: String? = nil, createdMs: Int64 = 0, updatedMs: Int64 = 0,
         pinned: Bool = false, proposed: Bool = false, revision: Int64? = nil) {
        self.id = id
        self.revision = revision
        self.scope = scope
        self.text = text
        self.by = by
        self.agent = agent
        self.session = session
        self.createdMs = createdMs
        self.updatedMs = updatedMs
        self.pinned = pinned
        self.proposed = proposed
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int64.self, forKey: .id)
        revision = try c.decodeIfPresent(Int64.self, forKey: .revision)
        scope = try c.decode(String.self, forKey: .scope)
        text = try c.decode(String.self, forKey: .text)
        by = (try? c.decodeIfPresent(String.self, forKey: .by)) ?? "you"
        agent = try? c.decodeIfPresent(AgentKind.self, forKey: .agent)
        session = try? c.decodeIfPresent(String.self, forKey: .session)
        createdMs = (try? c.decodeIfPresent(Int64.self, forKey: .createdMs)) ?? 0
        updatedMs = (try? c.decodeIfPresent(Int64.self, forKey: .updatedMs)) ?? createdMs
        pinned = (try? c.decodeIfPresent(Bool.self, forKey: .pinned)) ?? false
        proposed = (try? c.decodeIfPresent(Bool.self, forKey: .proposed)) ?? false
    }
}

/// Pure grouping and wording for the Notes screen and the Inbox card.
enum NoteBook {
    struct Group: Identifiable, Equatable {
        let scope: String
        let notes: [Note]
        var id: String { scope }
        var name: String { NoteBook.scopeName(scope) }
    }

    static func scopeName(_ scope: String) -> String {
        scope.isEmpty ? "Everywhere" : URL(fileURLWithPath: scope).lastPathComponent
    }

    /// Proposals waiting for a decision, newest first.
    static func proposals(_ notes: [Note]) -> [Note] {
        notes.filter(\.proposed).sorted { ($0.createdMs, $0.id) > ($1.createdMs, $1.id) }
    }

    /// Added notes by scope: everywhere first, then repos by name; in each, pinned
    /// first, then newest first (the order agents get them in).
    static func groups(_ notes: [Note]) -> [Group] {
        let added = notes.filter { !$0.proposed }
        let byScope = Dictionary(grouping: added, by: \.scope)
        let scopes = byScope.keys.sorted { a, b in
            if a.isEmpty != b.isEmpty { return a.isEmpty }
            let (na, nb) = (scopeName(a), scopeName(b))
            if na.caseInsensitiveCompare(nb) != .orderedSame {
                return na.localizedCaseInsensitiveCompare(nb) == .orderedAscending
            }
            return a < b
        }
        return scopes.map { scope in
            Group(scope: scope, notes: (byScope[scope] ?? []).sorted { a, b in
                if a.pinned != b.pinned { return a.pinned }
                return (a.createdMs, a.id) > (b.createdMs, b.id)
            })
        }
    }

    /// Who added it: "Claude", "you", "Mia".
    static func author(_ note: Note) -> String {
        if let agent = note.agent, agent != .unknown { return agent.displayName }
        return note.by == "you" ? "You" : note.by
    }

    /// The Inbox card's title: "Claude suggests a note for styrman".
    static func suggestion(_ note: Note) -> String {
        let place = note.isGlobal ? "everywhere" : "for \(note.scopeName)"
        let who = note.agent.map { $0 == .unknown ? "An agent" : $0.displayName } ?? author(note)
        return "\(who) suggests a note \(place)"
    }

    /// Whether this phone may add, edit and decide notes, or only propose them:
    /// in team mode members propose, owners and approvers decide.
    static func canDecide(teamMode: Bool, isOwner: Bool, role: String?) -> Bool {
        guard teamMode, !isOwner else { return true }
        return role == "owner" || role == "approver"
    }
}
