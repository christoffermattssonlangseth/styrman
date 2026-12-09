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

    enum CodingKeys: String, CodingKey {
        case id, repo, kind, key, label
        case repoName = "repo_name", createdMs = "created_ms"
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

enum AllowRules {
    /// The Mac offers a rule after this many approvals (styrd's `SUGGEST_AFTER`).
    static let suggestAfter = 5
}
