import Foundation
import Testing
@testable import Styrman

@Suite("CrewModel")
@MainActor
struct CrewModelTests {
    private func makeSession(
        id: String,
        agent: String = "claude",
        cwd: String = "/Users/me/work/harbor",
        name: String? = nil,
        status: String = "working",
        helperOf: String? = nil,
        askedBy: String? = nil,
        createdMs: Int64 = 1_000,
        updatedMs: Int64 = 2_000
    ) -> SessionSummary {
        var obj: [String: Any] = [
            "id": id,
            "agent": agent,
            "native_id": "native-\(id)",
            "cwd": cwd,
            "shared": true,
            "status": status,
            "created_ms": createdMs,
            "updated_ms": updatedMs,
            "last_seq": 1,
            "accepts_prompts": true,
        ]
        if let name { obj["name"] = name }
        if let helperOf { obj["helper_of"] = helperOf }
        if let askedBy { obj["asked_by"] = askedBy }
        let data = try! JSONSerialization.data(withJSONObject: obj)
        return try! JSONDecoder().decode(SessionSummary.self, from: data)
    }

    @Test func crewGraphCentersLeadAndSplitsHelpersAndAskedBy() {
        let lead = makeSession(id: "lead", agent: "claude", name: "Retry queue", status: "working", askedBy: "other")
        let h1 = makeSession(id: "h1", agent: "codex", name: "Jitter tests", status: "working", helperOf: "lead", createdMs: 1_100)
        let h2 = makeSession(id: "h2", agent: "antigravity", name: "Metrics", status: "needs_approval", helperOf: "lead", createdMs: 1_200)
        let other = makeSession(id: "other", agent: "claude", cwd: "/Users/me/work/beacon", name: "Relay", status: "waiting")

        let graph = CrewGraph.build(
            for: "lead",
            in: [lead, h1, h2, other],
            timelineFor: { _ in nil },
            nowMs: 5_000
        )

        #expect(graph != nil)
        #expect(graph?.shouldShowStrip == true)
        #expect(graph?.lead.id == "lead")
        #expect(graph?.leftHelpers.map(\.id) == ["h1"])
        #expect(graph?.rightHelpers.map(\.id) == ["h2"])
        #expect(graph?.askedBy?.id == "other")
        #expect(graph?.hasWaitingMember == true)
    }

    @Test func webFitsEightActiveHelpersIncludingCrossProjectPeer() {
        for count in 0...12 {
            let lead = makeSession(id: "lead", askedBy: "asker")
            let asker = makeSession(id: "asker", cwd: "/elsewhere")
            let helpers = (0..<count).map { i in
                makeSession(id: "h\(i)", status: i == 0 ? "needs_approval" : i == 1 ? "done" : "working",
                            helperOf: "lead", createdMs: Int64(i))
            }
            let graph = CrewGraph.build(for: "lead", in: [lead, asker] + helpers, timelineFor: { _ in nil })!
            for size in [CGSize(width: 320, height: 88), CGSize(width: 393, height: 88),
                         CGSize(width: 720, height: 132)] {
                let layout = CrewWebLayout(graph: graph, size: size)
                #expect(layout.nodes.count == min(8, count - (count >= 2 ? 1 : 0)) + 2)
                #expect(Set(layout.nodes.map(\.id)) == Set(([graph.lead] + graph.shownHelpers + [graph.askedBy!]).map(\.id)))
                for (i, node) in layout.nodes.enumerated() {
                    #expect(CGRect(origin: .zero, size: size).contains(node.frame))
                    for other in layout.nodes.dropFirst(i + 1) {
                        #expect(!node.frame.intersects(other.frame), "\(count) helpers, \(size), \(node.id) and \(other.id)")
                    }
                }

            }
        }
    }

    @Test func switchingKeepsEveryTargetAndNeighbourOrder() {
        let sessions = [makeSession(id: "lead", askedBy: "asker"),
                        makeSession(id: "asker", cwd: "/elsewhere")] + (0..<15).map {
            makeSession(id: "h\($0)", status: $0 == 14 ? "done" : "working",
                        helperOf: "lead", createdMs: Int64($0))
        }
        let lead = CrewGraph.build(for: "lead", in: sessions, timelineFor: { _ in nil })!
        let helper = CrewGraph.build(for: "h14", in: sessions, timelineFor: { _ in nil })!
        #expect(lead.hiddenHelperCount == 7)
        #expect(!helper.shownHelpers.contains(where: { $0.id == "h14" }))
        #expect(helper.currentMember.id == "h14")
        for id in lead.members.map(\.id) {
            #expect(lead.position(of: id) != nil)
            #expect(lead.position(of: id) == helper.position(of: id))
        }
        #expect(lead.position(of: "asker") == 0)
        #expect(lead.position(of: "h0")! < lead.position(of: "lead")!)
        #expect(lead.position(of: "h14")! > lead.position(of: "lead")!)
    }

    @Test func compactHelpersPrioritizeAttentionAndKeepFinishedInCounts() {
        let statuses = ["working", "done", "working", "needs_approval", "working",
                        "needs_approval", "waiting", "working", "done", "needs_approval", "working"]
        let sessions = [makeSession(id: "lead")] + statuses.enumerated().map { i, status in
            makeSession(id: "h\(i)", status: status, helperOf: "lead", createdMs: Int64(i))
        }
        let graph = CrewGraph.build(for: "lead", in: sessions, timelineFor: { _ in nil })!
        #expect(graph.compactHelpers.map(\.id) == ["h3", "h5", "h9", "h0", "h2"])
        #expect(graph.waitingHelperCount == 3)
        #expect(graph.workingHelperCount == 5)
        #expect(graph.doneHelperCount == 2)
        #expect(graph.shownHelpers.count == 8)
        #expect(graph.hiddenHelperCount == 3)
        #expect(graph.shownHelpers.allSatisfy { !$0.isDone })
        let helper = CrewGraph.build(for: "h3", in: sessions, timelineFor: { _ in nil })!
        #expect(helper.currentMember.id == "h3")
        #expect(helper.compactHelpers.map(\.id) == ["h5", "h9", "h0", "h2", "h4"])
    }

    @Test func crewGraphCollapsesWhenNoHelpersOrAskedBy() {
        let solo = makeSession(id: "solo", agent: "claude", status: "working")
        let graph = CrewGraph.build(for: "solo", in: [solo], timelineFor: { _ in nil }, nowMs: 5_000)
        #expect(graph?.shouldShowStrip == false)
    }

    @Test func crewGraphDetectsOutboundAndInboundStyrAskTraffic() {
        let lead = makeSession(id: "lead", agent: "claude", status: "working", updatedMs: 10_000)
        let hWorking = makeSession(id: "hw", agent: "codex", status: "working", helperOf: "lead", updatedMs: 10_000)
        let hReplied = makeSession(id: "hr", agent: "antigravity", status: "waiting", helperOf: "lead", updatedMs: 9_500)

        let tlWorking = SessionTimeline(sessionId: "hw")
        tlWorking.apply([
            Event(session: "hw", seq: 1, atMs: 9_000, source: "remote",
                  kind: .userMessage(text: "Message from Claude (harbor), sent through Styrman:\n\nCheck jitter bounds.", fromPhone: true))
        ])

        let tlReplied = SessionTimeline(sessionId: "hr")
        tlReplied.apply([
            Event(session: "hr", seq: 1, atMs: 8_000, source: "remote",
                  kind: .userMessage(text: "Message from Claude (harbor), sent through Styrman:\n\nAudit metrics.", fromPhone: true)),
            Event(session: "hr", seq: 2, atMs: 9_500, source: "agent",
                  kind: .assistantMessage(id: "r1", text: "Metrics look good.", delta: false))
        ])

        let outTraffic = CrewGraph.detectTraffic(helper: hWorking, lead: lead, helperTimeline: tlWorking, nowMs: 10_500)
        let inTraffic = CrewGraph.detectTraffic(helper: hReplied, lead: lead, helperTimeline: tlReplied, nowMs: 10_500)
        #expect(outTraffic == .outbound)
        #expect(inTraffic == .inbound)
    }

    @Test func fleetModelSortsWaitingFirstAndDoneLast() {
        let conn = DaemonConnection.fixture()
        let machines = FleetModel.build(connections: [conn])
        #expect(machines.count == 1)
        let families = machines[0].families
        #expect(families.count >= 3)
        // First family must be the one waiting for user approval (harbor lead).
        #expect(families.first?.hasWaitingForUser == true)
        // Last family must be the finished one (done).
        #expect(families.last?.isAllDone == true)
    }
}
