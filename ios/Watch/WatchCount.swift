// The latest list from the phone, kept in the app group: the app shows it at launch
// (marked as old) and the complication shows its count.

import Foundation

enum WatchCount {
    static let widgetKind = "NeedsYou"
    private static let payloadKey = "watch.lastPayload"

    private static var defaults: UserDefaults? {
        (Bundle.main.object(forInfoDictionaryKey: "StyrmanAppGroup") as? String)
            .flatMap { UserDefaults(suiteName: $0) }
    }

    static func save(_ payload: WatchPayload) {
        defaults?.set(WatchWire.encode(payload), forKey: payloadKey)
    }

    static func load() -> WatchPayload? {
        defaults?.data(forKey: payloadKey).flatMap { WatchWire.decode(WatchPayload.self, $0) }
    }
}
