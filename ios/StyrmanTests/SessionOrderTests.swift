import Foundation
import Observation
import Testing
@testable import Styrman

@Suite struct SessionOrderTests {
    private func session(
        _ id: String,
        status: String = "working",
        createdMs: Int64 = 1000,
        updatedMs: Int64 = 1000,
        helperOf: String? = nil,
        shared: Bool = true
    ) -> SessionSummary {
        let h = helperOf.map { #","helper_of":"\#($0)""# } ?? ""
        let json = #"{"id":"\#(id)","agent":"claude","native_id":"native-\#(id)","cwd":"/tmp/repo","title":"\#(id)","shared":\#(shared),"status":"\#(status)","created_ms":\#(createdMs),"updated_ms":\#(updatedMs),"last_seq":1\#(h)}"#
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

    @Test @MainActor func indexedRegroupMatchesPreviousOrderAndSections() {
        let lead = session("lead", updatedMs: 100)
        let helper = session("helper", status: "waiting", createdMs: 200, helperOf: lead.id)
        let nested = session("nested", status: "needs_approval", updatedMs: 2_000, helperOf: helper.id)
        let deep = session("deep", status: "done", updatedMs: 5_000, helperOf: nested.id)
        let working = session("working", updatedMs: 1_500)
        let done = session("done", status: "done", updatedMs: 4_000)
        let orphan = session("orphan", status: "waiting", helperOf: "missing")
        let cycleA = session("cycleA", status: "done", updatedMs: 10, helperOf: "cycleB")
        let cycleB = session("cycleB", status: "working", updatedMs: 10, helperOf: "cycleA")
        let left = DaemonConnection(local: SessionListPeer())
        let right = DaemonConnection(local: SessionListPeer())
        let machines = Machines(offline: [left, right])

        for asking in [nested, session(nested.id, status: "working", updatedMs: 2_000, helperOf: helper.id)] {
            left.receiveLocal(.sessions([working, helper, asking, lead, deep]))
            right.receiveLocal(.sessions([done, orphan, cycleA, cycleB]))
            let rows = left.sessions + right.sessions
            let expected = previousRegroup(rows)
            #expect(machines.sessions == expected.ordered)
            #expect(machines.grouped == expected.grouped)
            let active = expected.ordered.filter { row in
                expected.grouped.working.contains(row) || expected.grouped.needsYou.contains(row)
            }
            #expect(machines.activeSessions == active)

            let saved = [lead.id, done.id, working.id, orphan.id]
            let fixed = SessionOrder.arrange(saved: saved, sessions: machines.sessions).ordered
            #expect(fixed.map(\.id) == saved)
            let ids = Set(fixed.map(\.id))
            let lines = SessionLine.lines(fixed + machines.sessions.filter { !ids.contains($0.id) }, open: [])
            #expect(lines.map(\.id) == [lead.id, helper.id, done.id, working.id, orphan.id,
                                        asking.id, deep.id, cycleB.id, cycleA.id])
        }
    }

    /// Reference the former linear parent walk and family grouping.
    @MainActor private func previousRegroup(_ rows: [SessionSummary]) -> (ordered: [SessionSummary], grouped: Machines.Grouped) {
        func root(_ row: SessionSummary, in all: [SessionSummary]) -> String {
            var current = row
            var seen = Set([row.id])
            while let parent = current.helperOf, let next = all.first(where: { $0.id == parent }) {
                guard seen.insert(next.id).inserted else { return row.id }
                current = next
            }
            return current.id
        }
        var ranks: [String: Int64] = [:]
        for row in rows {
            let family = root(row, in: rows)
            if row.id == family || row.status == .needsApproval || row.status == .error {
                ranks[family] = max(ranks[family] ?? .min, row.spokeOrUpdatedMs)
            }
        }
        let sorted = rows.sorted { a, b in
            let ra = root(a, in: rows), rb = root(b, in: rows)
            let ta = ranks[ra] ?? a.spokeOrUpdatedMs, tb = ranks[rb] ?? b.spokeOrUpdatedMs
            if ta != tb { return ta > tb }
            if ra != rb { return ra > rb }
            if (ra == a.id) != (rb == b.id) { return ra == a.id }
            return SessionSummary.newerFirst(a, b)
        }
        var result = Machines.Grouped()
        for row in sorted {
            let family = sorted.filter { root($0, in: sorted) == root(row, in: sorted) }
            let section = family.contains { $0.status == .needsApproval || $0.status == .error }
                ? .needsYou : family.map(SessionSection.own).min() ?? .done
            switch section {
            case .working: result.working.append(row)
            case .needsYou: result.needsYou.append(row)
            case .done: result.done.append(row)
            }
        }
        return (sorted, result)
    }

    @Test @MainActor func equalTimestampUpdateKeepsConnectionOrderAndOnlyNotifiesItsOwnLookup() {
        let connection = DaemonConnection(local: SessionListPeer())
        let a = session("a"), b = session("b")
        connection.receiveLocal(.sessions([a, b]))
        let own = ConversationRedrawTests.Box(), unrelated = ConversationRedrawTests.Box()
        let navigation = ConversationRedrawTests.Box()
        withObservationTracking({ _ = connection.session(a.id) }, onChange: { own.fired = true })
        withObservationTracking({ _ = connection.session(b.id) }, onChange: { unrelated.fired = true })
        withObservationTracking({ _ = connection.sessionsForNavigation }, onChange: { navigation.fired = true })

        var changed = a
        changed.name = "Renamed"
        connection.receiveLocal(.sessionUpdated(changed))

        #expect(connection.sessions == [changed, b])
        #expect(connection.session(a.id) == changed)
        #expect(own.fired)
        #expect(!unrelated.fired)
        #expect(!navigation.fired)

        let moved = session(a.id, updatedMs: a.updatedMs - 1)
        connection.receiveLocal(.sessionUpdated(moved))
        #expect(connection.sessions == [b, moved])
        #expect(connection.session(a.id) == moved)
        #expect(connection.session(b.id) == b)
        #expect(!navigation.fired)
        connection.receiveLocal(.sessionUpdated(session(b.id, helperOf: a.id)))
        #expect(navigation.fired)
    }

    @Test @MainActor func structuralUpdatesPublishImmediatelyAndFlushAnyPendingDelta() async throws {
        let connection = DaemonConnection(local: SessionListPeer())
        let machines = Machines(offline: [connection])
        let lead = session("lead")
        let helper = session("helper", helperOf: lead.id)
        connection.receiveLocal(.sessions([lead, helper]))
        var edited = lead
        edited.name = "Current task"
        connection.receiveLocal(.sessionUpdated(edited))
        #expect(machines.sessions.contains(lead))
        #expect(connection.session(lead.id) == edited)

        let asking = session(helper.id, status: "needs_approval", helperOf: lead.id)
        connection.receiveLocal(.sessionUpdated(asking))
        #expect(machines.grouped.needsYou == [edited, asking])
        #expect(connection.helperAsking(lead.id) == asking)
        #expect(connection.existingTimeline(for: asking.id) != nil)

        let done = session(lead.id, status: "done", shared: false)
        connection.receiveLocal(.sessionUpdated(done))
        #expect(machines.sessions.contains(done))
        connection.receiveLocal(.sessionRemoved(id: asking.id))
        #expect(connection.session(asking.id) == nil)
        #expect(machines.grouped.done == [done])

        let absent = ConversationRedrawTests.Box()
        withObservationTracking({ _ = connection.session(asking.id) }, onChange: { absent.fired = true })
        connection.receiveLocal(.sessionUpdated(helper))
        #expect(absent.fired)
        #expect(machines.grouped.working == [done, helper])

        let latePublication = ConversationRedrawTests.Box()
        withObservationTracking({ _ = connection.sessions }, onChange: { latePublication.fired = true })
        try await Task.sleep(for: .milliseconds(200))
        #expect(!latePublication.fired)
    }

    @Test @MainActor func ordinaryDeltasAcrossMachinesPublishTogether() async throws {
        let left = DaemonConnection(local: SessionListPeer())
        let right = DaemonConnection(local: SessionListPeer())
        let machines = Machines(offline: [left, right])
        let a = session("a"), b = session("b", updatedMs: 500)
        left.receiveLocal(.sessions([a]))
        right.receiveLocal(.sessions([b]))
        let layout = machines.layout
        let published = ConversationRedrawTests.Box()
        withObservationTracking({ _ = machines.sessions }, onChange: { published.fired = true })

        var finalA = a
        finalA.activity = "First pass"
        left.receiveLocal(.sessionUpdated(finalA))
        finalA.activity = "Second pass"
        left.receiveLocal(.sessionUpdated(finalA))
        var finalB = b
        finalB.activity = "In progress"
        right.receiveLocal(.sessionUpdated(finalB))
        #expect(!published.fired)
        #expect(machines.sessions == [a, b])

        for _ in 0..<40 where !published.fired { try await Task.sleep(for: .milliseconds(25)) }
        #expect(published.fired)
        #expect(machines.sessions == [finalA, finalB])
        #expect(machines.layout == layout)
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

@MainActor private struct SessionListPeer: LocalDaemon {
    let host = "Test Mac"
    func start(on connection: DaemonConnection) {}
    func send(_ message: ClientMsg, on connection: DaemonConnection) -> Bool { true }
    func request(_ path: String, query: [URLQueryItem], method: String, body: Data?,
                 on connection: DaemonConnection) throws -> (Data, Int) { (Data(), 404) }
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
