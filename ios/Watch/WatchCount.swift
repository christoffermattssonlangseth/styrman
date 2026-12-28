// What the complication shows, kept in the app group: only the count and when the
// phone listed it, never what was asked.

import Foundation

enum WatchCount {
    static let widgetKind = "NeedsYou"
    private static let faceKey = "watch.face"
    /// After this the count is shown as not checked lately.
    static let staleAfter: TimeInterval = 30 * 60

    struct Face: Codable, Equatable {
        let count: Int
        let atMs: Int64
        /// A Mac couldn't be reached, so a zero isn't a confirmed zero.
        let partial: Bool

        var at: Date { Date(timeIntervalSince1970: Double(atMs) / 1000) }
    }

    private static var defaults: UserDefaults? {
        (Bundle.main.object(forInfoDictionaryKey: "StyrmanAppGroup") as? String)
            .flatMap { UserDefaults(suiteName: $0) }
    }

    static func save(_ payload: WatchPayload) {
        let face = Face(count: payload.count, atMs: payload.atMs, partial: !payload.unreachable.isEmpty)
        defaults?.set(try? JSONEncoder().encode(face), forKey: faceKey)
    }

    static func load() -> Face? {
        defaults?.data(forKey: faceKey).flatMap { try? JSONDecoder().decode(Face.self, from: $0) }
    }
}
