import Foundation
import Observation

struct WorkloadItem: Decodable, Equatable, Identifiable {
    enum Kind: String, Decodable {
        case checks, job, night

        var label: String {
            switch self {
            case .checks: "Checks"
            case .job: "Job"
            case .night: "Night run"
            }
        }
    }

    enum State: String, Decodable {
        case waiting, running, held
    }

    let id: String
    let kind: Kind
    let label: String
    let session: String?
    let queuedAt: Int64
    let startedAt: Int64?
    let state: State
    /// What a `styr turn` runs (nil for everything else).
    let command: String?
    /// Milliseconds its processes have used no CPU, when the Mac flagged it as
    /// looking stuck (nil otherwise, and from older Macs).
    let stuckMs: Int64?

    private enum CodingKeys: String, CodingKey {
        case id, kind, label, session, state, command
        case queuedAt = "queued_at", startedAt = "started_at", stuckMs = "stuck_ms"
    }

    var looksStuck: Bool { state == .running && stuckMs != nil }

    var timeOrigin: Date {
        Date(timeIntervalSince1970: Double(startedAt ?? queuedAt) / 1000)
    }
}

struct WorkloadSnapshot: Decodable, Equatable {
    let items: [WorkloadItem]
    let paused: Bool
    let autoHold: String?
    let otherHeavy: UInt32
    let buildBytes: UInt64?
    /// When this Mac's quiet hours end ("08:00"), while they are on. Old Macs: nil.
    let quietUntil: String?
    /// Waiting items held only for quiet hours.
    let quietHeld: UInt32

    private enum CodingKeys: String, CodingKey {
        case items, paused
        case autoHold = "auto_hold", otherHeavy = "other_heavy", buildBytes = "build_bytes"
        case quietUntil = "quiet_until", quietHeld = "quiet_held"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        items = try c.decode([WorkloadItem].self, forKey: .items)
        paused = try c.decode(Bool.self, forKey: .paused)
        autoHold = try c.decodeIfPresent(String.self, forKey: .autoHold)
        otherHeavy = try c.decode(UInt32.self, forKey: .otherHeavy)
        buildBytes = try c.decodeIfPresent(UInt64.self, forKey: .buildBytes)
        quietUntil = try c.decodeIfPresent(String.self, forKey: .quietUntil)
        quietHeld = try c.decodeIfPresent(UInt32.self, forKey: .quietHeld) ?? 0
    }

    /// "3 held for quiet hours", or nil when nothing is.
    var quietHeldText: String? {
        quietHeld > 0 ? "\(quietHeld) held for quiet hours" : nil
    }

    var running: [WorkloadItem] { items.filter { $0.state == .running } }
    var waiting: [WorkloadItem] { items.filter { $0.state != .running } }
}

@MainActor @Observable
final class WorkloadModel {
    private(set) var snapshot: WorkloadSnapshot?
    var error: String?
    @ObservationIgnored private var viewers = 0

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

    var isOpen: Bool { viewers > 0 }

    func receive(_ value: WorkloadSnapshot) {
        guard isOpen else { return }
        snapshot = value
        error = nil
    }

    func reset() {
        snapshot = nil
        error = nil
    }
}

/// How strained a Mac is, and what the owner could end to help (the daemon's
/// machine watchdog). Older Macs never send it.
struct MachineHealth: Decodable, Equatable, Sendable {
    enum Level: String, Decodable, Sendable {
        case ok, strained, critical

        /// A level from a newer Mac still means it isn't fine.
        init(from decoder: Decoder) throws {
            self = Level(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .strained
        }
    }

    struct IdleHelper: Decodable, Equatable, Identifiable, Sendable {
        let session: String
        let name: String
        let idleSinceMs: Int64
        var id: String { session }

        private enum CodingKeys: String, CodingKey {
            case session, name, idleSinceMs = "idle_since_ms"
        }
    }

    struct Simulator: Decodable, Equatable, Identifiable, Sendable {
        let udid: String
        let name: String
        let inUse: Bool?
        var id: String { udid }

        private enum CodingKeys: String, CodingKey { case udid, name, inUse = "in_use" }
    }

    struct BuildFolder: Decodable, Equatable, Identifiable, Sendable {
        let path: String
        let bytes: UInt64
        var id: String { path }
    }

    struct LogEntry: Decodable, Equatable, Hashable, Sendable {
        let atMs: Int64
        let text: String

        private enum CodingKeys: String, CodingKey { case atMs = "at_ms", text }
    }

    let level: Level
    let holding: Bool
    let load: Double?
    let swapBytes: UInt64?
    let freeBytes: UInt64?
    let sessions: Int
    let idleSessions: Int
    let idleHelpers: [IdleHelper]
    let simulators: [Simulator]
    let buildFolders: [BuildFolder]
    let log: [LogEntry]

    private enum CodingKeys: String, CodingKey {
        case level, holding, load, sessions, simulators, log
        case swapBytes = "swap_bytes", freeBytes = "free_bytes", idleSessions = "idle_sessions"
        case idleHelpers = "idle_helpers", buildFolders = "build_folders"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        level = try c.decode(Level.self, forKey: .level)
        holding = try c.decodeIfPresent(Bool.self, forKey: .holding) ?? false
        load = try c.decodeIfPresent(Double.self, forKey: .load)
        swapBytes = try c.decodeIfPresent(UInt64.self, forKey: .swapBytes)
        freeBytes = try c.decodeIfPresent(UInt64.self, forKey: .freeBytes)
        sessions = try c.decodeIfPresent(Int.self, forKey: .sessions) ?? 0
        idleSessions = try c.decodeIfPresent(Int.self, forKey: .idleSessions) ?? 0
        idleHelpers = try c.decodeIfPresent([IdleHelper].self, forKey: .idleHelpers) ?? []
        simulators = try c.decodeIfPresent([Simulator].self, forKey: .simulators) ?? []
        buildFolders = try c.decodeIfPresent([BuildFolder].self, forKey: .buildFolders) ?? []
        log = try c.decodeIfPresent([LogEntry].self, forKey: .log) ?? []
    }

    /// Booted simulators that no build uses.
    var idleSimulators: [Simulator] { simulators.filter { $0.inUse != true } }

    var title: String {
        switch level {
        case .ok: "Mac OK"
        case .strained: "Mac strained"
        case .critical: "Mac critically strained"
        }
    }

    /// "Load 400, swap 22.0 GB, disk 6.0 GB free"
    var numbers: String {
        var parts: [String] = []
        if let load { parts.append("load \(Int(load.rounded()))") }
        if let swapBytes { parts.append("swap \(Self.gigabytes(swapBytes))") }
        if let freeBytes { parts.append("disk \(Self.gigabytes(freeBytes)) free") }
        let text = parts.joined(separator: ", ")
        return text.prefix(1).uppercased() + text.dropFirst()
    }

    static func gigabytes(_ bytes: UInt64) -> String {
        String(format: "%.1f GB", Double(bytes) / 1e9)
    }

    /// What the owner may end or shut down: only offered while critical.
    var offeredHelpers: [IdleHelper] { level == .critical ? idleHelpers : [] }
    var offeredSimulators: [Simulator] { level == .critical ? idleSimulators : [] }

    /// The names an action is about to touch, for its confirmation.
    static func listed(_ names: [String], limit: Int = 8) -> String {
        let shown = names.prefix(limit).joined(separator: ", ")
        return names.count > limit ? "\(shown) and \(names.count - limit) more" : shown
    }
}

@MainActor @Observable
final class MachineModel {
    private(set) var health: MachineHealth?
    /// Apart from `health`, so the session list redraws only when this flips.
    private(set) var critical = false
    /// An action was sent and hasn't been answered.
    private(set) var pending = false
    /// What came of the last action.
    private(set) var outcome: String?

    func receive(_ value: MachineHealth) {
        if health != value { health = value }
        if critical != (value.level == .critical) { critical = value.level == .critical }
    }

    func began() {
        pending = true
        outcome = nil
    }

    func finished(_ message: String?) {
        pending = false
        outcome = message
    }

    func reset() {
        health = nil
        if critical { critical = false }
        finished(nil)
    }
}
