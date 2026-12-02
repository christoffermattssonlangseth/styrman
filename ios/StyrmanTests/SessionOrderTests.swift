import Foundation
import Testing
@testable import Styrman

@Suite struct SessionOrderTests {
    private func session(
        _ id: String,
        status: String = "working",
        createdMs: Int64 = 1000,
        updatedMs: Int64 = 1000,
        helperOf: String? = nil
    ) -> SessionSummary {
        let h = helperOf.map { #","helper_of":"\#($0)""# } ?? ""
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"native-\#(id)","cwd":"/tmp/repo","title":"\#(id)","shared":true,"status":"\#(status)","created_ms":\#(createdMs),"updated_ms":\#(updatedMs),"last_seq":1\#(h)}"#
        return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
    }

    private func freshDefaults() -> UserDefaults {
        let suite = "SessionOrderTests.\(UUID().uuidString)"
        let d = UserDefaults(suiteName: suite)!
        d.removePersistentDomain(forName: suite)
        return d
    }

    @Test func newSessionsGoFirstNewestByCreatedMs() {
        let a = session("a", createdMs: 100)
        let b = session("b", createdMs: 200)
        let c = session("c", createdMs: 300)
        let d = session("d", createdMs: 400)

        let (ordered, saved) = SessionOrder.arrange(saved: ["b", "a"], sessions: [a, b, c, d])
        #expect(ordered.map(\.id) == ["d", "c", "b", "a"])
        #expect(saved == ["d", "c", "b", "a"])
    }

    @Test func savedOrderStaysFixedWhenStatusOrUpdatedMsChange() {
        let initial = [
            session("a", status: "working", createdMs: 100, updatedMs: 100),
            session("b", status: "done", createdMs: 200, updatedMs: 200),
            session("c", status: "needs_approval", createdMs: 300, updatedMs: 300),
        ]
        let saved = ["b", "c", "a"]
        let (first, _) = SessionOrder.arrange(saved: saved, sessions: initial)
        #expect(first.map(\.id) == ["b", "c", "a"])

        let mutated = [
            session("a", status: "needs_approval", createdMs: 100, updatedMs: 9000),
            session("b", status: "working", createdMs: 200, updatedMs: 500),
            session("c", status: "done", createdMs: 300, updatedMs: 10000),
        ]
        let (second, nextSaved) = SessionOrder.arrange(saved: saved, sessions: mutated)
        #expect(second.map(\.id) == ["b", "c", "a"])
        #expect(nextSaved == ["b", "c", "a"])
    }

    /// A session out of sight (the list not loaded yet, its machine offline) keeps
    /// its place for when it's back.
    @Test func sessionsOutOfSightKeepTheirPlace() {
        let a = session("a", createdMs: 100)
        let c = session("c", createdMs: 300)

        let (ordered, saved) = SessionOrder.arrange(saved: ["a", "away", "c"], sessions: [c, a])
        #expect(ordered.map(\.id) == ["a", "c"])
        #expect(saved == ["a", "away", "c"])
        // Before the list has loaded: nothing shows, nothing is forgotten.
        #expect(SessionOrder.arrange(saved: ["a", "c"], sessions: []).newSavedIds == ["a", "c"])
    }

    @Test func helpersWithPresentParentAreExcludedOrphansAreIncluded() {
        let parent = session("p", createdMs: 100)
        let helper = session("h", createdMs: 200, helperOf: "p")
        let orphan = session("o", createdMs: 300, helperOf: "missing")

        let (ordered, saved) = SessionOrder.arrange(saved: ["h", "p"], sessions: [parent, helper, orphan])
        #expect(ordered.map(\.id) == ["o", "p"])
        #expect(saved == ["o", "p"])
    }

    @Test @MainActor func movesAndPersistenceWork() {
        let defaults = freshDefaults()
        let order = SessionOrder(defaults: defaults)
        #expect(order.mode == .byStatus)

        order.mode = .fixed
        #expect(defaults.string(forKey: "listOrder") == "fixed")

        let list = [
            session("a", createdMs: 100),
            session("b", createdMs: 200),
            session("c", createdMs: 300),
        ]
        let arranged = order.arrange(list)
        #expect(arranged.map(\.id) == ["c", "b", "a"])

        order.move(fromOffsets: IndexSet(integer: 2), toOffset: 0, in: ["c", "b", "a"])
        #expect(order.ids == ["a", "c", "b"])

        order.moveToTop("b")
        #expect(order.ids == ["b", "a", "c"])

        order.moveToBottom("b")
        #expect(order.ids == ["a", "c", "b"])

        // Reloading from the same defaults restores both mode and order.
        let reloaded = SessionOrder(defaults: defaults)
        #expect(reloaded.mode == .fixed)
        #expect(reloaded.ids == ["a", "c", "b"])
    }
}
