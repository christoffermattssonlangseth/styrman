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
