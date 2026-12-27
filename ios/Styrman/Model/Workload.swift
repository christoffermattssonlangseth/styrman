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
