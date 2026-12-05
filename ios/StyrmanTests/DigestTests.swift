import Foundation
import Testing
@testable import Styrman

@Suite struct DigestTests {
    private func freshDefaults() -> UserDefaults {
        let suite = "DigestTests.\(UUID().uuidString)"
        let d = UserDefaults(suiteName: suite)!
        d.removePersistentDomain(forName: suite)
        return d
    }

    @Test func summaryFormatsPluralSingularAndOmitsZeroes() {
        #expect(DigestFormat.summary(turns: 3, edits: 4, commands: 12) == "3 turns · edited 4 files · 12 commands")
        #expect(DigestFormat.summary(turns: 1, edits: 1, commands: 1) == "1 turn · edited 1 file · 1 command")
        #expect(DigestFormat.summary(turns: 2, edits: 0, commands: 5) == "2 turns · 5 commands")
        #expect(DigestFormat.summary(turns: 0, edits: 3, commands: 0) == "edited 3 files")
        #expect(DigestFormat.summary(turns: 0, edits: 0, commands: 1) == "1 command")
        #expect(DigestFormat.summary(turns: 1, edits: 0, commands: 0) == "1 turn")
        #expect(DigestFormat.summary(turns: 0, edits: 0, commands: 0) == "")
    }

    @Test func awayTrackerTriggersOnlyAfterTwentyMinutesAndConsumesOnce() {
        let defaults = freshDefaults()
        let leftAt: Int64 = 1_700_000_000_000

        // Short absence (< 20 min) does not trigger.
        AwayTracker.recordLeft(at: leftAt, defaults: defaults)
        #expect(AwayTracker.consumeIfAway(at: leftAt + AwayTracker.minAwayMs - 1, defaults: defaults) == nil)
        // Consumed even when short.
        #expect(AwayTracker.consumeIfAway(at: leftAt + AwayTracker.minAwayMs + 60_000, defaults: defaults) == nil)

        // Exactly 20 minutes triggers once.
        AwayTracker.recordLeft(at: leftAt, defaults: defaults)
        #expect(AwayTracker.consumeIfAway(at: leftAt + AwayTracker.minAwayMs, defaults: defaults) == leftAt)
        #expect(AwayTracker.consumeIfAway(at: leftAt + AwayTracker.minAwayMs + 1_000, defaults: defaults) == nil)
    }

    @Test func protocolEncodesGetDigestAndDecodesDigest() throws {
        let data = try JSONEncoder().encode(ClientMsg.getDigest(sinceMs: 1_700_000_000_000))
        let json = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        #expect(json?["type"] as? String == "get_digest")
        #expect((json?["since_ms"] as? NSNumber)?.int64Value == 1_700_000_000_000)

        let raw = #"""
        {
          "type": "digest",
          "since_ms": 1700000000000,
          "items": [
            {
              "session": "s1",
              "turns": 3,
              "edits": ["a.swift", "b.swift"],
              "commands": 1,
              "last_answer": "All tests pass.",
              "last_ms": 1700000005000
            },
            {
              "session": "s2",
              "turns": 1,
              "commands": 0,
              "last_ms": 1700000002000
            }
          ]
        }
        """#
        let msg = try JSONDecoder().decode(ServerMsg.self, from: Data(raw.utf8))
        guard case .digest(let sinceMs, let items) = msg else {
            Issue.record("expected .digest")
            return
        }
        #expect(sinceMs == 1_700_000_000_000)
        #expect(items.count == 2)
        #expect(items[0].session == "s1")
        #expect(items[0].summaryLine == "3 turns · edited 2 files · 1 command")
        #expect(items[0].lastAnswer == "All tests pass.")
        #expect(items[1].session == "s2")
        #expect(items[1].edits.isEmpty)
        #expect(items[1].lastAnswer == nil)
    }
}
