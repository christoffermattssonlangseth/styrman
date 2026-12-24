// Push levels: each kind of alert comes now, waits for a round-up at chosen times, or
// never comes. Kept by each Mac for this device; nothing is stored in the app.

import Foundation

enum PushLevel: String, Codable, CaseIterable, Identifiable, Sendable {
    case now, roundUp = "round_up", never

    var id: Self { self }

    var label: String {
        switch self {
        case .now: "Now"
        case .roundUp: "Round-up"
        case .never: "Never"
        }
    }
}

/// The kinds of alert, by their names in `PushPlan.levels`.
enum AlertKind: String, CaseIterable, Identifiable, Sendable {
    case approvals, failures, finished, shared, jobs, nights, tasks, usage, updates, brief

    var id: Self { self }

    var label: String {
        switch self {
        case .approvals: "Approvals and questions"
        case .failures: "Errors and budget"
        case .finished: "Finished turns"
        case .shared: "Newly shared sessions"
        case .jobs: "Jobs"
        case .nights: "Night runs"
        case .tasks: "Tasks and decks"
        case .usage: "Usage decisions made for you"
        case .updates: "Agent updates"
        case .brief: "Morning brief"
        }
    }

    /// Errors can't wait: the Mac sends them now also when asked to round them up.
    var levels: [PushLevel] { self == .failures ? [.now, .never] : PushLevel.allCases }

    /// "When a turn finishes" switches these off as a whole.
    var needsFinishedSwitch: Bool { self == .finished || self == .shared || self == .nights }
}

/// What this device chose on one Mac, as that Mac confirmed it.
struct PushPlan: Decodable, Equatable, Sendable {
    /// Offered when the first kind goes to the round-up: without a time none would come.
    static let suggestedTimes = ["12:00", "18:00"]
    static let maxTimes = 8

    private(set) var levels: [String: PushLevel] = [:]
    var times: [String] = []
    private(set) var bundleUntilMs: Int64?

    private enum K: String, CodingKey {
        case levels, times, bundleUntilMs = "bundle_until_ms"
    }

    init(levels: [String: PushLevel] = [:], times: [String] = [], bundleUntilMs: Int64? = nil) {
        self.levels = levels
        self.times = times
        self.bundleUntilMs = bundleUntilMs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: K.self)
        // A level from a newer Mac reads as Now, like on the Mac.
        levels = (try c.decodeIfPresent([String: String].self, forKey: .levels) ?? [:])
            .mapValues { PushLevel(rawValue: $0) ?? .now }
        times = try c.decodeIfPresent([String].self, forKey: .times) ?? []
        bundleUntilMs = try c.decodeIfPresent(Int64.self, forKey: .bundleUntilMs)
    }

    func level(_ kind: AlertKind) -> PushLevel { levels[kind.rawValue] ?? .now }

    mutating func set(_ kind: AlertKind, to level: PushLevel) {
        levels[kind.rawValue] = level == .now ? nil : level
        if level == .roundUp, times.isEmpty { times = Self.suggestedTimes }
    }

    /// Whether this answer from the Mac has what `edit` asked for (the Mac sorts the times).
    func keeps(_ edit: PushPlan) -> Bool { levels == edit.levels && Set(times) == Set(edit.times) }

    var usesRoundUp: Bool { levels.values.contains(.roundUp) }

    /// What "Add a time" adds: an hour after the last one, or the first hour not taken.
    var nextFreeTime: String? {
        let last = times.last.flatMap(Self.minutes) ?? 11 * 60
        return (1...24).lazy.map { Self.time((last + $0 * 60) % (24 * 60)) }.first { !times.contains($0) }
    }

    /// When the running bundle ends, if one runs.
    func bundleEnd(at now: Date) -> Date? {
        guard let bundleUntilMs else { return nil }
        let end = Date(timeIntervalSince1970: Double(bundleUntilMs) / 1000)
        return end > now ? end : nil
    }

    /// Minutes after midnight ⇄ "HH:MM" (the Mac's clock, so no time zone here).
    static func minutes(_ time: String) -> Int? {
        let parts = time.split(separator: ":").compactMap { Int($0) }
        guard parts.count == 2, (0..<24).contains(parts[0]), (0..<60).contains(parts[1]) else { return nil }
        return parts[0] * 60 + parts[1]
    }

    static func time(_ minutes: Int) -> String {
        String(format: "%02d:%02d", minutes / 60 % 24, minutes % 60)
    }
}
