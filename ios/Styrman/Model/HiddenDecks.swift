// HiddenDecks: decks the user put away on this device. A hidden deck leaves the
// session list and the Inbox's open decks; the Inbox keeps it under "Hidden".

import Foundation

enum HiddenDecks {
    /// @AppStorage key: deck ids joined by newlines.
    static let key = "hiddenDeckIds"

    static func ids(_ raw: String) -> Set<String> {
        Set(raw.split(separator: "\n").map(String.init))
    }

    static func adding(_ id: String, to raw: String) -> String {
        var s = ids(raw)
        s.insert(id)
        return s.sorted().joined(separator: "\n")
    }

    static func removing(_ id: String, from raw: String) -> String {
        var s = ids(raw)
        s.remove(id)
        return s.sorted().joined(separator: "\n")
    }

    /// Drop ids of decks the machines no longer have, so the list doesn't grow forever.
    static func pruned(_ raw: String, known: Set<String>) -> String {
        ids(raw).intersection(known).sorted().joined(separator: "\n")
    }
}
