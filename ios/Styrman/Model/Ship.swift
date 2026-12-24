import Foundation
import Observation

/// "Ship it": a repository's ready work and the run landing it (`ServerMsg.ship`).
struct ShipRepo: Decodable, Equatable, Identifiable, Sendable {
    let repo: String
    let repoName: String
    let base: String
    let baseCommit: String
    let sha256: String
    let recipe: [RecipeStep]
    let needsAccept: Bool
    let blocked: String?
    let items: [Item]
    let leftOut: [LeftOut]
    let run: Run?

    var id: String { repo }

    enum StepKind: String, Sendable {
        case merge, checks, backup, install, health, undo
        /// A step from a newer daemon.
        case unknown

        var label: String {
            switch self {
            case .merge: "Merge"
            case .checks: "Checks"
            case .backup: "Backup"
            case .install: "Install"
            case .health: "Health check"
            case .undo: "Undo"
            case .unknown: "Step"
            }
        }
    }

    enum StepState: String, Sendable {
        case waiting, running, passed, failed, skipped, unknown
    }

    enum Outcome: String, Sendable {
        case queued, running, installed, failed, undone
        case undoFailed = "undo_failed"
        case canceled, unknown

        var isUnderWay: Bool { self == .queued || self == .running }
    }

    struct RecipeStep: Decodable, Equatable, Sendable {
        let kind: StepKind
        let commands: [String]

        private enum CodingKeys: String, CodingKey { case kind, commands }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            kind = StepKind(rawValue: try c.decode(String.self, forKey: .kind)) ?? .unknown
            commands = try c.decodeIfPresent([String].self, forKey: .commands) ?? []
        }
    }

    struct Item: Decodable, Equatable, Identifiable, Sendable {
        let id: String
        let title: String
        let commit: String
        let note: String?
        let checks: ChecksBrief?
        let changes: String?

        /// "214 tests pass · 3 files changed, 40 insertions(+) · Two removals, both asked for"
        var detail: String {
            [checks?.summary ?? "Not checked on its own", changes, note]
                .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
        }
    }

    struct LeftOut: Decodable, Equatable, Sendable {
        let title: String
        let reason: String
    }

    struct Step: Decodable, Equatable, Sendable {
        let kind: StepKind
        let state: StepState
        let summary: String?
        let output: String?

        private enum CodingKeys: String, CodingKey { case kind, state, summary, output }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            kind = StepKind(rawValue: try c.decode(String.self, forKey: .kind)) ?? .unknown
            state = StepState(rawValue: try c.decodeIfPresent(String.self, forKey: .state) ?? "waiting") ?? .unknown
            summary = try c.decodeIfPresent(String.self, forKey: .summary)
            output = try c.decodeIfPresent(String.self, forKey: .output)
        }
    }

    struct Run: Decodable, Equatable, Sendable {
        let id: String
        let outcome: Outcome
        let titles: [String]
        let steps: [Step]
        let message: String?
        /// After a failed undo: the worktree kept until the owner put things right.
        let kept: String?

        private enum CodingKeys: String, CodingKey { case id, outcome, titles, steps, message, kept }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = try c.decode(String.self, forKey: .id)
            outcome = Outcome(rawValue: try c.decode(String.self, forKey: .outcome)) ?? .unknown
            titles = try c.decodeIfPresent([String].self, forKey: .titles) ?? []
            steps = try c.decodeIfPresent([Step].self, forKey: .steps) ?? []
            message = try c.decodeIfPresent(String.self, forKey: .message)
            kept = try c.decodeIfPresent(String.self, forKey: .kept)
        }
    }

    private enum CodingKeys: String, CodingKey {
        case repo, base, sha256, recipe, blocked, items, run
        case repoName = "repo_name", baseCommit = "base_commit"
        case needsAccept = "needs_accept", leftOut = "left_out"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        repo = try c.decode(String.self, forKey: .repo)
        repoName = try c.decode(String.self, forKey: .repoName)
        base = try c.decodeIfPresent(String.self, forKey: .base) ?? ""
        baseCommit = try c.decodeIfPresent(String.self, forKey: .baseCommit) ?? ""
        sha256 = try c.decodeIfPresent(String.self, forKey: .sha256) ?? ""
        recipe = try c.decodeIfPresent([RecipeStep].self, forKey: .recipe) ?? []
        needsAccept = try c.decodeIfPresent(Bool.self, forKey: .needsAccept) ?? false
        blocked = try c.decodeIfPresent(String.self, forKey: .blocked)
        items = try c.decodeIfPresent([Item].self, forKey: .items) ?? []
        leftOut = try c.decodeIfPresent([LeftOut].self, forKey: .leftOut) ?? []
        run = try c.decodeIfPresent(Run.self, forKey: .run)
    }

    var isUnderWay: Bool { run?.outcome.isUnderWay == true }

    static func changes(_ n: Int) -> String { n == 1 ? "1 change" : "\(n) changes" }

    /// "Ship 3 changes in harbor: checks pass".
    var headline: String {
        if let run, run.outcome.isUnderWay {
            return "\(run.outcome == .queued ? "Waiting to ship" : "Shipping") \(repoName)"
        }
        if items.isEmpty {
            return switch run?.outcome {
            case .installed: "Shipped \(repoName)"
            case .undone: "Undone: \(repoName)"
            case .undoFailed: "Undo failed: \(repoName)"
            case .failed, .canceled: "Not shipped: \(repoName)"
            default: "Ship \(repoName)"
            }
        }
        let title = "Ship \(Self.changes(items.count)) in \(repoName)"
        let failing = items.filter { $0.checks?.isBad == true }.count
        if failing > 0 { return "\(title): checks fail for \(failing)" }
        return items.allSatisfy { $0.checks?.isPassed == true } ? "\(title): checks pass" : title
    }

    /// Ship can be tapped (when connected).
    var canShip: Bool { !items.isEmpty && !needsAccept && blocked == nil && !isUnderWay }
}

/// The body of `ServerMsg.ship`.
struct ShipList: Decodable {
    let repos: [ShipRepo]?
}

/// An item at the commit the card showed.
struct ShipPick: Codable, Equatable, Sendable {
    let id: String
    let commit: String
}

/// One Mac's ship cards, fed only while a view shows them (like `WorkloadModel`).
@MainActor @Observable
final class ShipModel {
    private(set) var repos: [ShipRepo] = []
    /// The Mac refused, or the request didn't reach it.
    var error: String?
    /// A tap was sent and nothing has come back yet: the buttons wait.
    private(set) var pending = false
    @ObservationIgnored private var viewers = 0

    var isOpen: Bool { viewers > 0 }

    func open() -> Bool {
        viewers += 1
        return viewers == 1
    }

    func close() -> Bool {
        guard viewers > 0 else { return false }
        viewers -= 1
        if viewers == 0 { reset() }
        return viewers == 0
    }

    func receive(_ value: [ShipRepo]) {
        guard isOpen else { return }
        if repos != value { repos = value }
        pending = false
    }

    func began() {
        error = nil
        pending = true
    }

    func failed(_ message: String) {
        error = message
        pending = false
    }

    func reset() {
        repos = []
        error = nil
        pending = false
    }
}
