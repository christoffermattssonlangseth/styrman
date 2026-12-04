import Foundation
import Testing
@testable import Styrman

@Suite struct InboxTests {
    private func session(
        _ id: String,
        status: String = "waiting",
        shared: Bool = true,
        updatedMs: Int64 = 1_000
    ) throws -> SessionSummary {
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"n-\#(id)","cwd":"/tmp/repo","title":"\#(id)","shared":\#(shared),"status":"\#(status)","created_ms":500,"updated_ms":\#(updatedMs),"last_seq":1}"#
        return try JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    private func freshDefaults() -> UserDefaults {
        let suite = "InboxTests.\(UUID().uuidString)"
        let d = UserDefaults(suiteName: suite)!
        d.removePersistentDomain(forName: suite)
        return d
    }

    @Test func filtersToSharedNeedsUserAndOrdersApprovalsFirstThenNewest() throws {
        let sessions = [
            try session("working", status: "working", updatedMs: 9_000),
            try session("done", status: "done", updatedMs: 8_000),
            try session("unshared", status: "waiting", shared: false, updatedMs: 7_000),
            try session("wait-old", status: "waiting", updatedMs: 2_000),
            try session("wait-new", status: "waiting", updatedMs: 5_000),
            try session("approve-old", status: "needs_approval", updatedMs: 1_000),
            try session("approve-new", status: "needs_approval", updatedMs: 4_000),
        ]

        let visible = InboxFilter.visible(sessions, cleared: InboxCleared())
        #expect(visible.map(\.id) == ["approve-new", "approve-old", "wait-new", "wait-old"])
    }

    @Test func openPermissionPromotesWaitingSessionAheadOfPlainWaiting() throws {
        let sessions = [
            try session("wait-newer", status: "waiting", updatedMs: 5_000),
            try session("wait-with-perm", status: "waiting", updatedMs: 2_000),
        ]

        let visible = InboxFilter.visible(sessions, openPermissions: ["wait-with-perm"], cleared: InboxCleared())
        #expect(visible.map(\.id) == ["wait-with-perm", "wait-newer"])
    }

    @Test func markDoneHidesUntilUpdatedMsAdvancesAndPersists() throws {
        let defaults = freshDefaults()
        var cleared = InboxCleared.load(from: defaults)
        let s1 = try session("s1", status: "waiting", updatedMs: 3_000)

        #expect(!cleared.isCleared(sessionId: "s1", updatedMs: 3_000))
        cleared.markDone(sessionId: "s1", updatedMs: 3_000, saveTo: defaults)

        let reloaded = InboxCleared.load(from: defaults)
        #expect(reloaded.isCleared(sessionId: "s1", updatedMs: 3_000))
        #expect(InboxFilter.visible([s1], cleared: reloaded).isEmpty)

        // When the session updates to a newer timestamp, it reappears.
        let s1Updated = try session("s1", status: "waiting", updatedMs: 3_001)
        #expect(!reloaded.isCleared(sessionId: "s1", updatedMs: 3_001))
        #expect(InboxFilter.visible([s1Updated], cleared: reloaded).map(\.id) == ["s1"])
    }
}
