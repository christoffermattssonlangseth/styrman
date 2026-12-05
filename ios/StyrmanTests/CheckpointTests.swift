import Foundation
import Testing
@testable import Styrman

@Suite struct CheckpointTests {
    @Test func decodesCheckpointsPreviewAndRevertedMessages() throws {
        let cpJSON = #"{"type":"checkpoints","session":"s1","checkpoints":[{"seq":12,"at_ms":1700000000000,"label":"Refactor parser","before_revert":false,"files":["a.swift","b.swift"]},{"seq":10,"at_ms":1699999000000,"label":"Big import","too_big":"file exceeds 50 MB limit (big.bin)"}]}"#
        let msg = try JSONDecoder().decode(ServerMsg.self, from: Data(cpJSON.utf8))
        guard case .checkpoints(let sid, let list) = msg else {
            Issue.record("expected .checkpoints, got \(msg)")
            return
        }
        #expect(sid == "s1")
        #expect(list.count == 2)
        #expect(list[0].seq == 12)
        #expect(list[0].files == ["a.swift", "b.swift"])
        #expect(list[0].tooBig == nil)
        #expect(list[1].seq == 10)
        #expect(list[1].tooBig == "file exceeds 50 MB limit (big.bin)")

        let previewJSON = #"{"type":"revert_preview","session":"s1","seq":12,"label":"Refactor parser","at_ms":1700000000000,"diff":"diff --git a/a.swift b/a.swift\n@@ -1 +1 @@\n-new\n+old\n","truncated":false,"later_turns":["Fix tests"],"other_sessions":["codex (review)"]}"#
        let previewMsg = try JSONDecoder().decode(ServerMsg.self, from: Data(previewJSON.utf8))
        guard case .revertPreview(let preview) = previewMsg else {
            Issue.record("expected .revertPreview, got \(previewMsg)")
            return
        }
        #expect(preview.session == "s1")
        #expect(preview.seq == 12)
        #expect(preview.laterTurns == ["Fix tests"])
        #expect(preview.otherSessions == ["codex (review)"])

        let revertedJSON = #"{"type":"reverted","session":"s1","seq":12,"undo_seq":15}"#
        let revertedMsg = try JSONDecoder().decode(ServerMsg.self, from: Data(revertedJSON.utf8))
        guard case .reverted(let rsid, let seq, let undoSeq) = revertedMsg else {
            Issue.record("expected .reverted, got \(revertedMsg)")
            return
        }
        #expect(rsid == "s1")
        #expect(seq == 12)
        #expect(undoSeq == 15)
    }

    @Test func revertWarningMentionsLaterTurnsAndOtherSessions() {
        let base = RevertWarning.message(laterTurns: [], otherSessions: [])
        #expect(base.contains("entire folder"))
        #expect(base.contains("backup checkpoint"))
        #expect(!base.contains("later turn"))
        #expect(!base.contains("other session"))

        let both = RevertWarning.message(
            laterTurns: ["Fix tests", "Polish UI"],
            otherSessions: ["codex (review)"]
        )
        #expect(both.contains("2 later turns"))
        #expect(both.contains("Fix tests, Polish UI"))
        #expect(both.contains("Another session in this folder"))
        #expect(both.contains("codex (review)"))
    }
}
