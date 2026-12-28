// Approvals that learn: after the user allowed the same kind of request in a
// repo many times (and never denied it), the Mac offers to always allow it there.
// Accepting makes a visible, removable rule; matching requests are then answered
// "allow once" by the Mac, and the session's timeline says so.

import Foundation

/// A personal always-allow rule on one Mac.
struct AllowRule: Codable, Hashable, Identifiable, Sendable {
    let id: Int64
    /// The repo's root folder.
    let repo: String
    let repoName: String
    /// The tool kind: `execute`, `edit`, `fetch`, …
    let kind: String
    /// A command prefix (`cargo test`), `edit-in-repo`, or a tool name.
    let key: String
    /// In words (Markdown): "`cargo test`", "edits inside styrman", "`WebFetch`".
    let label: String
    let createdMs: Int64
    let worktrees: Bool
    let supportsWorktrees: Bool

    enum CodingKeys: String, CodingKey {
        case id, repo, kind, key, label, worktrees
        case repoName = "repo_name", createdMs = "created_ms"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int64.self, forKey: .id)
        repo = try c.decode(String.self, forKey: .repo)
        repoName = try c.decode(String.self, forKey: .repoName)
        kind = try c.decode(String.self, forKey: .kind)
        key = try c.decode(String.self, forKey: .key)
        label = try c.decode(String.self, forKey: .label)
        createdMs = try c.decode(Int64.self, forKey: .createdMs)
        let scope = try c.decodeIfPresent(Bool.self, forKey: .worktrees)
        worktrees = scope ?? false
        supportsWorktrees = scope != nil
    }
}

/// The Mac's offer, after an approval, to always allow its kind in its repo.
struct AllowSuggestion: Codable, Hashable, Sendable {
    let repo: String
    let repoName: String
    let kind: String
    let key: String
    let label: String
    let count: Int

    enum CodingKeys: String, CodingKey {
        case repo, kind, key, label, count
        case repoName = "repo_name"
    }

    /// "You've allowed `cargo test` 6 times in styrman."
    var question: String {
        "You've allowed \(label) \(count) times in \(repoName). Always allow it here?"
    }

    /// The same offer, whichever request brought it.
    var identity: String { "\(repo)\u{1}\(kind)\u{1}\(key)" }
}

/// A suggestion that came back for a request the user answered in a session.
struct PendingAllowSuggestion: Hashable, Sendable {
    let session: String
    let request: String
    let suggestion: AllowSuggestion
}

/// The always-allow rule "Always for this repo" makes on an approval card.
struct AlwaysRuleOffer: Codable, Hashable, Sendable {
    /// The repo's root folder (the main checkout when asked from a linked worktree).
    let repo: String
    let repoName: String
    let kind: String
    let key: String
    let label: String
    /// Asked from a linked worktree: the rule covers the repo's worktrees.
    let worktrees: Bool

    enum CodingKeys: String, CodingKey {
        case repo, kind, key, label, worktrees
        case repoName = "repo_name"
    }

    init(repo: String, repoName: String, kind: String, key: String, label: String, worktrees: Bool = false) {
        self.repo = repo
        self.repoName = repoName
        self.kind = kind
        self.key = key
        self.label = label
        self.worktrees = worktrees
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        repo = try c.decode(String.self, forKey: .repo)
        repoName = try c.decode(String.self, forKey: .repoName)
        kind = try c.decode(String.self, forKey: .kind)
        key = try c.decode(String.self, forKey: .key)
        label = try c.decode(String.self, forKey: .label)
        worktrees = try c.decodeIfPresent(Bool.self, forKey: .worktrees) ?? false
    }
}

/// What "Always for this repo" would do on one open card; neither set, the card
/// doesn't offer it (a risky command, a question about pushing, team mode, …).
struct AlwaysOffer: Hashable, Sendable {
    /// An approval: the rule it makes.
    var rule: AlwaysRuleOffer? = nil
    /// A question whose picked answer the Mac can keep.
    var answer = false
    var repoName: String? = nil
}

/// "Don't ask me this again": your answer to an agent's multiple-choice question,
/// kept per repo. A new session there asking the same question with the same
/// options is answered with it.
struct SavedAnswer: Codable, Hashable, Identifiable, Sendable {
    let id: Int64
    let repo: String
    let repoName: String
    let question: String
    let answer: String
    let createdMs: Int64

    enum CodingKeys: String, CodingKey {
        case id, repo, question, answer
        case repoName = "repo_name", createdMs = "created_ms"
    }
}

enum AllowRules {
    /// The Mac offers a rule after this many approvals (styrd's `SUGGEST_AFTER`).
    static let suggestAfter = 5
}
