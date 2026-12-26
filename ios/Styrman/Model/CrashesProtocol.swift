// Crash cards (`GET /v1/crashes`): the app's crashes as the Mac groups them, one card
// per place it crashed, with Fix it (`POST /v1/crashes/{key}/fix`) and Done
// (`POST /v1/crashes/{key}/done`). Owner only. Every field is optional on the wire.

import Foundation

struct CrashCard: Codable, Equatable, Identifiable {
    struct Frame: Codable, Equatable {
        var binary: String
        var symbol: String?
        var location: String?
        var address: String
        var own: Bool

        init(binary: String, symbol: String? = nil, location: String? = nil, address: String, own: Bool) {
            self.binary = binary
            self.symbol = symbol
            self.location = location
            self.address = address
            self.own = own
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            binary = try c.decodeIfPresent(String.self, forKey: .binary) ?? ""
            symbol = try c.decodeIfPresent(String.self, forKey: .symbol)
            location = try c.decodeIfPresent(String.self, forKey: .location)
            address = try c.decodeIfPresent(String.self, forKey: .address) ?? ""
            own = try c.decodeIfPresent(Bool.self, forKey: .own) ?? false
        }
    }

    var key: String
    /// "iPhone", "iPad" or "Mac".
    var app: String
    /// Where it crashed, short: "SessionListView.apply".
    var place: String
    var reason: String
    /// The build's commit, when its symbols were kept.
    var build: String?
    /// When each crash happened (not when its report arrived), newest first.
    var crashedMs: [Int64]
    var count: Int
    var arrivedMs: Int64
    var frames: [Frame]
    /// Why frames are raw addresses, if they are.
    var unsymbolicated: String?
    var rolledBack: String?
    var fixSession: String?

    var id: String { key }

    enum CodingKeys: String, CodingKey {
        case key, app, place, reason, build, count, frames, unsymbolicated
        case crashedMs = "crashed_ms", arrivedMs = "arrived_ms", rolledBack = "rolled_back", fixSession = "fix_session"
    }

    init(key: String, app: String, place: String, reason: String = "", build: String? = nil,
         crashedMs: [Int64], count: Int, arrivedMs: Int64 = 0, frames: [Frame] = [],
         unsymbolicated: String? = nil, rolledBack: String? = nil, fixSession: String? = nil) {
        self.key = key
        self.app = app
        self.place = place
        self.reason = reason
        self.build = build
        self.crashedMs = crashedMs
        self.count = count
        self.arrivedMs = arrivedMs
        self.frames = frames
        self.unsymbolicated = unsymbolicated
        self.rolledBack = rolledBack
        self.fixSession = fixSession
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = try c.decodeIfPresent(String.self, forKey: .key) ?? ""
        app = try c.decodeIfPresent(String.self, forKey: .app) ?? ""
        place = try c.decodeIfPresent(String.self, forKey: .place) ?? ""
        reason = try c.decodeIfPresent(String.self, forKey: .reason) ?? ""
        build = try c.decodeIfPresent(String.self, forKey: .build)
        crashedMs = try c.decodeIfPresent([Int64].self, forKey: .crashedMs) ?? []
        count = try c.decodeIfPresent(Int.self, forKey: .count) ?? crashedMs.count
        arrivedMs = try c.decodeIfPresent(Int64.self, forKey: .arrivedMs) ?? 0
        frames = try c.decodeIfPresent([Frame].self, forKey: .frames) ?? []
        unsymbolicated = try c.decodeIfPresent(String.self, forKey: .unsymbolicated)
        rolledBack = try c.decodeIfPresent(String.self, forKey: .rolledBack)
        fixSession = try c.decodeIfPresent(String.self, forKey: .fixSession)
    }

    /// "iPhone app crashed".
    var title: String { "\(app.isEmpty ? "The" : app) app crashed" }

    /// "SessionListView.apply · build 99f365e1 · 2× today".
    func summary(now: Date = Date(), calendar: Calendar = .current) -> String {
        let build = "build \(self.build ?? "unknown")"
        return [place, build, times(now: now, calendar: calendar)].filter { !$0.isEmpty }.joined(separator: " · ")
    }

    /// "2× today", "3× today, 5× in all", or "1×".
    func times(now: Date = Date(), calendar: Calendar = .current) -> String {
        let today = crashedMs.filter {
            calendar.isDate(Date(timeIntervalSince1970: TimeInterval($0) / 1000), inSameDayAs: now)
        }.count
        if today == 0 { return "\(count)×" }
        return today >= count ? "\(today)× today" : "\(today)× today, \(count)× in all"
    }

    /// When the newest crash happened.
    var crashedAt: Date? { crashedMs.first.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) } }

    /// Its report reached the Mac much later than the crash (MetricKit's come the next launch).
    var arrivedLate: Bool {
        guard let first = crashedMs.first, arrivedMs > 0 else { return false }
        return arrivedMs - first > 30 * 60 * 1000
    }
}

struct CrashList: Codable, Equatable {
    var cards: [CrashCard]?
}

struct CrashFix: Codable, Equatable {
    var session: String?
}
