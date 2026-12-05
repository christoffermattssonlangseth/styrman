// Pure formatting and away-time tracking for the "While you were away" digest.

import Foundation

enum DigestFormat {
    /// Formats a compact summary like "3 turns · edited 4 files · 12 commands".
    /// Uses singular forms and omits zero parts.
    static func summary(turns: Int, edits: Int, commands: Int) -> String {
        var parts: [String] = []
        if turns > 0 {
            parts.append(turns == 1 ? "1 turn" : "\(turns) turns")
        }
        if edits > 0 {
            parts.append(edits == 1 ? "edited 1 file" : "edited \(edits) files")
        }
        if commands > 0 {
            parts.append(commands == 1 ? "1 command" : "\(commands) commands")
        }
        return parts.joined(separator: " · ")
    }
}

extension DigestItem {
    var summaryLine: String {
        DigestFormat.summary(turns: turns, edits: edits.count, commands: commands)
    }
}

enum AwayTracker {
    static let defaultsKey = "digest.leftAt"
    /// 20 minutes in milliseconds.
    static let minAwayMs: Int64 = 20 * 60 * 1_000

    static func nowMs() -> Int64 {
        Int64(Date().timeIntervalSince1970 * 1000)
    }

    static func recordLeft(at ms: Int64 = nowMs(), defaults: UserDefaults = .standard) {
        defaults.set(NSNumber(value: ms), forKey: defaultsKey)
    }

    /// Consumes the recorded departure timestamp. Returns it if the user was away
    /// for at least `minAwayMs`, otherwise nil.
    static func consumeIfAway(at now: Int64 = nowMs(), defaults: UserDefaults = .standard) -> Int64? {
        guard let num = defaults.object(forKey: defaultsKey) as? NSNumber else {
            return nil
        }
        defaults.removeObject(forKey: defaultsKey)
        let leftAt = num.int64Value
        guard leftAt > 0, now - leftAt >= minAwayMs else { return nil }
        return leftAt
    }
}
