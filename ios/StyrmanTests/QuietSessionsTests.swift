import Foundation
import Testing
@testable import Styrman

@Suite struct QuietSessionsTests {
    private func session(_ id: String, status: String = "waiting", updatedMs: Int64, helperOf: String? = nil) -> SessionSummary {
        let h = helperOf.map { #","helper_of":"\#($0)""# } ?? ""
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"native-\#(id)","cwd":"/tmp/repo","title":"\#(id)","shared":true,"status":"\#(status)","created_ms":1,"updated_ms":\#(updatedMs),"last_seq":1\#(h)}"#
        return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    private let now: Int64 = 10 * 60 * 60 * 1000
    private let hour: Int64 = 60 * 60 * 1000

    @Test func idleForHoursIsQuietRecentIsNot() {
        let old = session("old", updatedMs: now - 3 * hour)
        let recent = session("recent", updatedMs: now - hour)
        let split = QuietSessions.split([recent, old], nowMs: now)
        #expect(split.busy.map(\.id) == ["recent"])
        #expect(split.quiet.map(\.id) == ["old"])
    }

    @Test func workingApprovalOrErrorNeverQuiet() {
        for status in ["working", "needs_approval", "error"] {
            let s = session("s", status: status, updatedMs: now - 5 * hour)
            #expect(QuietSessions.split([s], nowMs: now).quiet.isEmpty, "\(status)")
        }
    }

    @Test func aFamilyGoesTogether() {
        let lead = session("lead", updatedMs: now - 5 * hour)
        let helper = session("helper", status: "working", updatedMs: now - 5 * hour, helperOf: "lead")
        #expect(QuietSessions.split([lead, helper], nowMs: now).quiet.isEmpty)
        // A helper active lately keeps its quiet lead in view, and the other way round.
        let fresh = session("helper", updatedMs: now - hour, helperOf: "lead")
        #expect(QuietSessions.split([lead, fresh], nowMs: now).quiet.isEmpty)
        let stale = session("helper", updatedMs: now - 4 * hour, helperOf: "lead")
        #expect(QuietSessions.split([lead, stale], nowMs: now).quiet.map(\.id) == ["lead", "helper"])
    }

    @MainActor
    @Test func arrowKeysSkipAFoldedQuietGroup() {
        let busy = session("busy", updatedMs: now - hour)
        let old = session("old", updatedMs: now - 5 * hour)
        let split = QuietSessions.split([busy, old], nowMs: now)
        let groups = [("", split.busy), (QuietSessions.title, split.quiet)]
        #expect(SessionListView.navigationOrder(groups, folded: [QuietSessions.title], open: [], shut: []) == ["busy"])
        #expect(SessionListView.navigationOrder(groups, folded: [], open: [], shut: []) == ["busy", "old"])
    }
}
