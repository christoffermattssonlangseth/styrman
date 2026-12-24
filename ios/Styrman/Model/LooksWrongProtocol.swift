// "This looks wrong": what the app saw, sent to the paired Mac
// (crates/styr-core/src/looks_wrong.rs), and the recent connection events that go
// with it.

import Foundation

struct LooksWrongReport: Codable, Equatable {
    struct App: Codable, Equatable {
        var version = ""
        /// When the running program was built.
        var built = ""
        var platform = ""
        var system = ""
    }
    struct Session: Codable, Equatable {
        var session = ""
        var lastSeq: UInt64 = 0
        var items: [Row] = []
        enum CodingKeys: String, CodingKey { case session, lastSeq = "last_seq", items }
    }
    struct Row: Codable, Equatable {
        /// The number of the event it came from, or "live-…" for a reply still arriving.
        var id = ""
        var kind = ""
        var onScreen = false
        enum CodingKeys: String, CodingKey { case id, kind, onScreen = "on_screen" }
    }

    var note = ""
    var app = App()
    var sessions: [Session] = []
    var events: [ConnectionEvent] = []
    /// Base64 JPEG.
    var screenshot: String?
}

struct ConnectionEvent: Codable, Equatable {
    var atMs: Int64 = 0
    var what = ""
    enum CodingKeys: String, CodingKey { case atMs = "at_ms", what }
}

struct LooksWrongSaved: Codable, Equatable { var id: String }

struct LooksWrongList: Codable, Equatable {
    struct Entry: Codable, Equatable, Identifiable {
        var id: String
        var createdMs: Int64?
        var note: String?
        var fixSession: String?
        enum CodingKeys: String, CodingKey { case id, createdMs = "created_ms", note, fixSession = "fix_session" }
    }
    var reports: [Entry]?
}

/// Without `shareScreenshot` the helper gets text only.
struct LooksWrongFixRequest: Codable, Equatable {
    var shareScreenshot = false
    enum CodingKeys: String, CodingKey { case shareScreenshot = "share_screenshot" }
}

struct LooksWrongFix: Codable, Equatable {
    var session: String?
    var queued: Bool?
}

/// The last connection changes of every Mac, for a report. In memory only.
@MainActor
final class ConnectionLog {
    static let shared = ConnectionLog()
    static let limit = 40
    private(set) var events: [ConnectionEvent] = []

    func add(_ what: String, at: Date = Date()) {
        // The same thing again in a row (a state set twice) says nothing new.
        guard events.last?.what != what else { return }
        events.append(ConnectionEvent(atMs: Int64(at.timeIntervalSince1970 * 1000), what: what))
        if events.count > Self.limit { events.removeFirst(events.count - Self.limit) }
    }
}
