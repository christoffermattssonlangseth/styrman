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

    @Test func latestActivityFirstAndHelpersMoveWithTheirLead() {
        let old = session("old", createdMs: 100, updatedMs: 900)
        let new = session("new", createdMs: 500, updatedMs: 600)
        let lead = session("lead", createdMs: 50, updatedMs: 100)
        let helper = session("helper", status: "needs_approval", createdMs: 60, updatedMs: 1000, helperOf: "lead")
        let order = SessionSummary.byActivity([new, helper, old, lead]).map(\.id)
        #expect(order == ["lead", "helper", "old", "new"])
        // A helper working (or answering its agent) doesn't lift its lead.
        let busy = session("helper", createdMs: 60, updatedMs: 1000, helperOf: "lead")
        #expect(SessionSummary.byActivity([new, busy, old, lead]).map(\.id) == ["old", "new", "lead", "helper"])
    }

    @Test func onlyAnAnswerOrQuestionMovesASession() {
        func spoke(_ id: String, updated: Int64, spoke: Int64) -> SessionSummary {
            let json = #"{"id":"\#(id)","agent":"claude","native_id":"n-\#(id)","shared":true,"status":"working","created_ms":1,"updated_ms":\#(updated),"last_seq":1,"spoke_ms":\#(spoke)}"#
            return try! JSONDecoder().decode(SessionSummary.self, from: Data(json.utf8))
        }
        // "busy" has worked the most recently, but "answered" answered last.
        let busy = spoke("busy", updated: 900, spoke: 100)
        let answered = spoke("answered", updated: 500, spoke: 400)
        #expect(SessionSummary.byActivity([busy, answered]).map(\.id) == ["answered", "busy"])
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

    @Test func sectionOrderPutsNeedsYouFirstAndMapsErrorToNeedsYou() {
        #expect(SessionSection.displayOrder == [.needsYou, .working, .done])
        #expect(SessionSection.needsYou.title == "Needs you")
        #expect(SessionSection.working.title == "Working")
        #expect(SessionSection.done.title == "Done")

        let errored = session("err", status: "error")
        let working = session("wrk", status: "working")
        let waiting = session("wait", status: "waiting")
        let approval = session("apr", status: "needs_approval")
        let done = session("dn", status: "done")

        #expect(SessionSection.own(errored) == .needsYou)
        #expect(SessionSection.own(approval) == .needsYou)
        #expect(SessionSection.own(waiting) == .needsYou)
        #expect(SessionSection.own(working) == .working)
        #expect(SessionSection.own(done) == .done)
    }

    @Test func migrateFoldedRenamesLegacyNeedsAttentionKey() {
        let migrated = SessionSection.migrateFolded(["Needs attention", "Done"])
        #expect(migrated == ["Needs you", "Done"])

        let unchanged = SessionSection.migrateFolded(["Done"])
        #expect(unchanged == ["Done"])
    }

    @Test func composerStopRequiresDelayAndEmptyActiveState() {
        let t0 = Date(timeIntervalSince1970: 1_000)

        // Before 1.5 s delay: stays false (disabled Send).
        #expect(!ComposerStop.shouldShow(
            canStop: true, status: .working, sending: false, isEmpty: true,
            armedAt: t0, now: t0.addingTimeInterval(0.0)
        ))
        #expect(!ComposerStop.shouldShow(
            canStop: true, status: .working, sending: false, isEmpty: true,
            armedAt: t0, now: t0.addingTimeInterval(1.49)
        ))

        // At and after 1.5 s delay: flips to Stop.
        #expect(ComposerStop.shouldShow(
            canStop: true, status: .working, sending: false, isEmpty: true,
            armedAt: t0, now: t0.addingTimeInterval(1.5)
        ))
        #expect(ComposerStop.shouldShow(
            canStop: true, status: .needsApproval, sending: false, isEmpty: true,
            armedAt: t0, now: t0.addingTimeInterval(2.0)
        ))

        // Disarmed / non-empty / sending / inactive / cannot stop: stays false.
        #expect(!ComposerStop.shouldShow(
            canStop: true, status: .working, sending: false, isEmpty: true,
            armedAt: nil, now: t0.addingTimeInterval(10)
        ))
        #expect(!ComposerStop.shouldShow(
            canStop: true, status: .working, sending: false, isEmpty: false,
            armedAt: t0, now: t0.addingTimeInterval(10)
        ))
        #expect(!ComposerStop.shouldShow(
            canStop: true, status: .working, sending: true, isEmpty: true,
            armedAt: t0, now: t0.addingTimeInterval(10)
        ))
        #expect(!ComposerStop.shouldShow(
            canStop: true, status: .waiting, sending: false, isEmpty: true,
            armedAt: t0, now: t0.addingTimeInterval(10)
        ))
        #expect(!ComposerStop.shouldShow(
            canStop: false, status: .working, sending: false, isEmpty: true,
            armedAt: t0, now: t0.addingTimeInterval(10)
        ))
    }
}

@Suite struct FamilyShortcutTests {
    private func s(_ id: String, helperOf: String? = nil, created: Int64) throws -> SessionSummary {
        var obj: [String: Any] = ["id": id, "agent": "claude", "native_id": "n-\(id)", "status": "working",
                                  "shared": true, "created_ms": created, "updated_ms": created, "last_seq": 0]
        if let helperOf { obj["helper_of"] = helperOf }
        return try JSONDecoder().decode(SessionSummary.self, from: JSONSerialization.data(withJSONObject: obj))
    }

    @Test func leadFirstThenHelpersByAge() throws {
        let all = [try s("L", created: 1), try s("H2", helperOf: "L", created: 3),
                   try s("H1", helperOf: "L", created: 2), try s("X", created: 0)]
        #expect(SessionDetailView.family(of: "H2", in: all) == ["L", "H1", "H2"])
        #expect(SessionDetailView.family(of: "L", in: all) == ["L", "H1", "H2"])
        #expect(SessionDetailView.family(of: "X", in: all) == ["X"])
    }
}

struct HelperNavigationTests {
    @Test func goingBackToTheLeadPopsInsteadOfPushing() {
        #expect(HelperNavigation.go(to: "claude", in: ["claude", "agy"]) == ["claude"])
        #expect(HelperNavigation.go(to: "agy", in: ["claude"]) == ["claude", "agy"])
        #expect(HelperNavigation.go(to: "codex", in: ["claude", "agy"]) == ["claude", "agy", "codex"])
    }
}
